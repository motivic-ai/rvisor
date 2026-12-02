#![forbid(unsafe_code)]

//! Reproducible Issue #100 & M3 snapshot benchmarks (`rvisor-warden-snapshot`).
//!
//! Run with:
//! `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench`
//!
//! Measures (3 trials each, reporting medians and `[min..max]` spread):
//! 1. **Delta write amplification & false-dirt filtering** across 16 MiB and 64 MiB
//!    sandboxes for BOTH **clustered** (package install) and **scattered** (heap
//!    mutation) dirty patterns (data vs index bytes separately, plus `filter_false_dirty`
//!    on vs off).
//! 2. **Delta restore at depth 1, 10, and 100 vs Full snapshot restore** (both
//!    fixed-offset `Full` and `BlobProfile`-ordered `Full`) of identical guest state,
//!    BOTH cold lazy restore and `BlobProfile` warm-preloaded restore, on both
//!    `LocalDirStore` and `MemoryStore`.
//! 3. **STW pause latency breakdown** (`table_dump` + `write_protect/freeze`) vs
//!    asynchronous background hash & commit time across 16 MiB and 64 MiB sandboxes.
//! 4. **STW pause and manifest size with one live task** (one-page address space, so the
//!    task record dominates), with default and with populated signal state.
//! 5. **Clean `MAP_PRIVATE` file pages**: STW pause of a Full snapshot of a read-faulted
//!    private file mapping, and the first `pwrite` over the whole file after it.
//! 6. **Shared anonymous memory across a restore**: cold restore, resident frames, touch,
//!    and post-restore delta snapshots (`16 MiB`, `256 MiB`, `1 GiB`; dense and sparse).
//!    The `shared-anon` rows build one extent covering the whole mapping (`alloc_extent` +
//!    `map_shared_anon_slice`), matching a mapping shared across `fork` (which materialises
//!    every gap). The `shared-anon (unforked)` sparse rows (`16 MiB`, `256 MiB`) build a
//!    single-process mapping via `mmap_anonymous` + `copy_out` to 1 page in 100, producing
//!    shared-anon objects only for resident fault-around ranges. Each size also reports an
//!    `alloc_extent (cal)` harness calibration row (`ExtentPool::alloc_extent` alone, timer
//!    stopped before `release_range`): `BenchHost::alloc_region` allocates both `pages`
//!    (`Vec<AtomicPage>`) and `baseline` (`vec![[0u8; PAGE_SIZE]; count]`) via `__rust_alloc`
//!    (for its runtime `count` this is `__rust_alloc` plus a `memset` per page, not
//!    `alloc_zeroed`) and eagerly zeroes every 4 KiB page of both buffers (2x extent size).

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LocalDirStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_abi::signal::{KernelSigAction, SIG_BLOCK, SIGUSR1, SIGUSR2, SigInfo, SigSet};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, LockLevel, MapSource, Platform,
    PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{ColumnSpec, QuiescenceDomain, TableConfig, TableSet, define_plain};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskHandleSet, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, LogicalPageRange, RestoreInput, RestoreOptions,
    SchemaRegistry, SnapshotEngine, SnapshotLineage, TableSource, address_space_object_id,
    is_shared_anon_object_id,
};

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;
const TRIALS: usize = 3;

// ===========================================================================
// Safe (#![forbid(unsafe_code)]) BenchHost + BenchPlatform
// ===========================================================================

#[repr(C, align(4096))]
struct AtomicPage([AtomicU8; PAGE_SIZE]);

impl AtomicPage {
    fn new_zeroed() -> Self {
        Self([const { AtomicU8::new(0) }; PAGE_SIZE])
    }

    fn snapshot_bytes(&self) -> [u8; PAGE_SIZE] {
        let mut out = [0u8; PAGE_SIZE];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.0[i].load(Ordering::Relaxed);
        }
        out
    }
}

struct RegionEntry {
    pages: Arc<Vec<AtomicPage>>,
    baseline: Vec<[u8; PAGE_SIZE]>,
}

struct BenchHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, RegionEntry>>,
    start: Instant,
    rng: AtomicU64,
}

impl BenchHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
            rng: AtomicU64::new(0xfeed_face_cafe_babe),
        }
    }
}

impl Host for BenchHost {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let count = len.div_ceil(PAGE_SIZE);
        let mut pages = Vec::with_capacity(count);
        for _ in 0..count {
            pages.push(AtomicPage::new_zeroed());
        }
        let arc = Arc::new(pages);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(
            id,
            RegionEntry {
                pages: arc,
                baseline: vec![[0u8; PAGE_SIZE]; count],
            },
        );
        Ok(HostRegion {
            id,
            base,
            len: count * PAGE_SIZE,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        bitmap_out.fill(0);
        let mut guard = self.regions.lock().unwrap();
        let entry = guard.get_mut(&region).ok_or(HostError::NotFound)?;
        let mut dirty = 0usize;
        for i in 0..page_count {
            let p = page_offset + i;
            if p >= entry.pages.len() {
                break;
            }
            let cur = entry.pages[p].snapshot_bytes();
            if cur != entry.baseline[p] {
                bitmap_out[i / 64] |= 1u64 << (i % 64);
                entry.baseline[p] = cur;
                dirty += 1;
            }
        }
        Ok(dirty)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        let mut x = self.rng.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        for chunk in buf.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            chunk.copy_from_slice(&x.to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_760_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _: &[u8]) {}
}

struct BenchPlatform {
    caps: PlatformCaps,
    layout: AddressSpaceLayout,
    next_space: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, Prot>>>>,
}

impl BenchPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            caps: PlatformCaps {
                arch: ArchKind::Arm64,
                cpu_feature_masking: false,
                native_dirty_tracking: false,
                precise_fault_access: true,
                device_mapping: false,
                vcpu_thread_movable: true,
                fp_state: Arm64::DEFAULT_FP_LAYOUT,
            },
            layout: ARM64_LAYOUT,
            next_space: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
        })
    }
}

impl Platform for BenchPlatform {
    fn caps(&self) -> PlatformCaps {
        self.caps
    }
    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }
    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap()
            .insert(id, RwLock::new(BTreeMap::new()));
        Ok(id)
    }
    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.spaces.write().unwrap().remove(&space);
        Ok(())
    }
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }
    fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        _: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        for i in 0..(at.len / self.layout.page_size) {
            pages.insert(at.start + i * self.layout.page_size, prot);
        }
        Ok(())
    }
    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        for i in 0..(at.len / self.layout.page_size) {
            if let Some(p) = pages.get_mut(&(at.start + i * self.layout.page_size)) {
                *p = prot;
            }
        }
        Ok(())
    }
    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        for i in 0..(at.len / self.layout.page_size) {
            pages.remove(&(at.start + i * self.layout.page_size));
        }
        Ok(())
    }
    fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
        Ok(Exit::Syscall)
    }
    fn get_fp_state(&self, _: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        out.fill(0);
        Ok(())
    }
    fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }
    fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "rvisor-snap-bench-{tag}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct BenchTaskRow {
        pub pid: u64,
        pub ticks: u64,
        pub flags: u64,
        pub aux: u64,
    }
}

fn fill_page(seed_a: u64, page: u64, dst: &mut [u8; PAGE_SIZE]) {
    let mut x = seed_a
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(page.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ 0x55aa_55aa_aa55_aa55;
    for chunk in dst.as_chunks_mut::<8>().0 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        *chunk = x.to_le_bytes();
    }
}

fn median_f64(vals: &mut [f64]) -> (f64, f64, f64) {
    vals.sort_by(|a, b| a.total_cmp(b));
    let med = vals[vals.len() / 2];
    (med, vals[0], vals[vals.len() - 1])
}

fn rw_prot() -> Prot {
    Prot::READ.union(Prot::WRITE)
}

// ===========================================================================
// Bench 1: Delta Write Amplification & False-Dirt Filtering
// ===========================================================================

#[derive(Copy, Clone)]
enum DirtyPattern {
    Clustered,
    Scattered,
}

impl DirtyPattern {
    fn label(self) -> &'static str {
        match self {
            Self::Clustered => "clustered",
            Self::Scattered => "scattered",
        }
    }
}

fn run_write_amp_bench(size_mib: usize, pattern: DirtyPattern, filter_false_dirty: bool) {
    let total_pages = (size_mib * 1024 * 1024) / PAGE_SIZE;
    let true_dirty_pages: usize = 256; // 1 MiB true change
    let false_dirty_pages: usize = 64; // 256 KiB rewritten with identical bytes (20% of 320 dirty)
    let changed_bytes = (true_dirty_pages * PAGE_SIZE) as u64;

    let mut data_bytes_list = Vec::with_capacity(TRIALS);
    let mut idx_bytes_list = Vec::with_capacity(TRIALS);
    let mut amp_list = Vec::with_capacity(TRIALS);
    let mut false_filtered_list = Vec::with_capacity(TRIALS);
    let mut stw_us_list = Vec::with_capacity(TRIALS);
    let mut bg_ms_list = Vec::with_capacity(TRIALS);
    let mut nodes_written_last = 0u64;
    let mut subtrees_reused_last = 0u64;

    for _trial in 0..TRIALS {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let pool = Arc::new(ExtentPool::new());
        let mm = MmManager::new(&ts, pool, BenchPlatform::new(), MmConfig::default()).unwrap();
        let reg = q.register();

        let as_h = mm.create_address_space(&reg).unwrap();
        let va = 0x1000_0000u64;
        mm.mmap_anonymous(
            &reg,
            as_h,
            va,
            (total_pages as u64) * PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();

        let mut buf = [0u8; PAGE_SIZE];
        for p in 0..total_pages {
            fill_page(1, p as u64, &mut buf);
            mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                .unwrap();
        }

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
        let mut lineage = SnapshotLineage::new();

        // Baseline Full snapshot (simulating base image).
        let _base = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
            &mut lineage,
            |_| {},
        )
        .unwrap();

        // Apply dirty workload (true dirty + false dirty).
        match pattern {
            DirtyPattern::Clustered => {
                // Contiguous 1 MiB run starting at page 512 + 64 contiguous false-dirty pages after it.
                let start = 512usize;
                for i in 0..true_dirty_pages {
                    let p = start + i;
                    fill_page(2, p as u64, &mut buf);
                    mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                        .unwrap();
                }
                for i in 0..false_dirty_pages {
                    let p = start + true_dirty_pages + i;
                    fill_page(1, p as u64, &mut buf); // exact base bytes!
                    mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                        .unwrap();
                }
            }
            DirtyPattern::Scattered => {
                let stride = (total_pages / (true_dirty_pages + false_dirty_pages)).max(1);
                for i in 0..true_dirty_pages {
                    let p = (i * stride) % total_pages;
                    fill_page(2, p as u64, &mut buf);
                    mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                        .unwrap();
                }
                for i in 0..false_dirty_pages {
                    let p = ((true_dirty_pages + i) * stride + 1) % total_pages;
                    fill_page(1, p as u64, &mut buf); // exact base bytes!
                    mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                        .unwrap();
                }
            }
        }

        let mut delta_opts = CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64);
        delta_opts.filter_false_dirty = filter_false_dirty;
        let delta =
            SnapshotEngine::capture_snapshot(&input, &store, delta_opts, &mut lineage, |_| {})
                .unwrap();

        let total_written = delta.stats.data_bytes_written + delta.stats.index_bytes_written;
        data_bytes_list.push(delta.stats.memory_data_bytes_written as f64);
        idx_bytes_list.push(delta.stats.extent_tree_index_bytes_written as f64);
        amp_list.push((total_written as f64) / (changed_bytes as f64));
        false_filtered_list.push(delta.stats.false_dirty_pages as f64);
        stw_us_list.push((delta.stats.stw_pause_ns as f64) / 1_000.0);
        bg_ms_list.push((delta.stats.background_commit_ns as f64) / 1_000_000.0);
        nodes_written_last = delta.stats.extent_tree_nodes_written;
        subtrees_reused_last = delta.stats.extent_tree_subtrees_reused;

        mm.destroy_address_space(&reg, as_h).unwrap();
    }

    let (data_med, _, _) = median_f64(&mut data_bytes_list);
    let (idx_med, _, _) = median_f64(&mut idx_bytes_list);
    let (amp_med, _, _) = median_f64(&mut amp_list);
    let (fd_med, _, _) = median_f64(&mut false_filtered_list);
    let (stw_med, stw_min, stw_max) = median_f64(&mut stw_us_list);
    let (bg_med, bg_min, bg_max) = median_f64(&mut bg_ms_list);

    println!(
        "{:>4} MiB | {:<9} | {:<6} | {:>10} | {:>10.0} | {:>9.0} | {:>6.3}x | {:>4.0}/64 | {:>5}/{:<4} | {:>7.1} us [{:.1}..{:.1}] | {:>6.2} ms [{:.2}..{:.2}]",
        size_mib,
        pattern.label(),
        if filter_false_dirty { "on" } else { "off" },
        changed_bytes,
        data_med,
        idx_med,
        amp_med,
        fd_med,
        nodes_written_last,
        subtrees_reused_last,
        stw_med,
        stw_min,
        stw_max,
        bg_med,
        bg_min,
        bg_max,
    );
}

// ===========================================================================
// Bench 2: Delta Restore at Depth 1, 10, 100 vs Full (Cold vs BlobProfile)
// ===========================================================================

fn run_depth_restore_bench(use_local_dir: bool) {
    let store_label = if use_local_dir {
        "LocalDirStore"
    } else {
        "MemoryStore"
    };
    let _tmp = use_local_dir.then(|| TempDirGuard::new("depth-restore"));
    let store: Arc<dyn BlobStore> = match &_tmp {
        Some(dir) => Arc::new(LocalDirStore::open(&dir.0).unwrap()),
        None => Arc::new(MemoryStore::new()),
    };

    // 16 MiB guest address space (4096 pages), 100 incremental delta steps!
    let total_pages = 4096usize;
    let va = 0x2000_0000u64;
    let base_page = va / PAGE_SIZE_U64;

    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let mm = MmManager::new(
        &ts,
        Arc::new(ExtentPool::new()),
        BenchPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        (total_pages as u64) * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    let mut buf = [0u8; PAGE_SIZE];
    for p in 0..total_pages {
        fill_page(10, p as u64, &mut buf);
        mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
            .unwrap();
    }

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
    let mut lineage = SnapshotLineage::new();

    // Step 0: base snapshot.
    let _s0 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    // Hot working set = 256 pages (1 MiB) scattered across the 16 MiB space
    // (simulating a realistic cold-start working set spread across code, heap, and libs).
    let hot_pages: Vec<u64> = (0..256u64)
        .map(|i| (i * 15 + 3) % (total_pages as u64))
        .collect();
    let profile = BlobProfile::new(
        "bench:hot-256",
        hot_pages
            .iter()
            .map(|&p| LogicalPageRange::new(address_space_object_id(1), base_page + p, 1))
            .collect(),
    );

    let mut manifest_d1 = None;
    let mut manifest_d10 = None;
    let mut manifest_d100 = None;

    // Run 100 delta steps, mutating 16 pages per step (including pages in the hot set!).
    for step in 1..=100u64 {
        for k in 0..16u64 {
            let p = ((step * 29 + k * 97) as usize) % total_pages;
            fill_page(100 + step, p as u64, &mut buf);
            mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                .unwrap();
        }
        let committed = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
            &mut lineage,
            |_| {},
        )
        .unwrap();
        if step == 1 {
            manifest_d1 = Some(committed.manifest_id);
        } else if step == 10 {
            manifest_d10 = Some(committed.manifest_id);
        } else if step == 100 {
            manifest_d100 = Some(committed.manifest_id);
        }
    }

    // Also capture TWO Full snapshots of the EXACT depth-100 state:
    // (a) Full split_fixed (no BlobProfile)
    // (b) Full laid out with BlobProfile (hot 256 pages contiguous at front of blob 0!)
    let mut full_lin_a = lineage.clone();
    let full_fixed = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut full_lin_a,
        |_| {},
    )
    .unwrap();

    let mut full_lin_b = lineage.clone();
    let mut full_prof_opts = CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64);
    full_prof_opts.layout_profile = Some(profile.clone());
    let full_profiled =
        SnapshotEngine::capture_snapshot(&input, &store, full_prof_opts, &mut full_lin_b, |_| {})
            .unwrap();

    mm.destroy_address_space(&reg, as_h).unwrap();

    println!(
        "\n--- Section 2 ({store_label}): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---"
    );
    println!(
        "{:<22} | {:<15} | {:>11} | {:>15} | {:>10} | {:>10} | {:>8}",
        "Snapshot", "Preload", "Restore+WS", "Spread [ms]", "BlobReads", "BytesRead", "WarmHits"
    );
    println!(
        "{:-<22}-+-{:-<15}-+-{:-<11}-+-{:-<15}-+-{:-<10}-+-{:-<10}-+-{:-<8}",
        "", "", "", "", "", "", ""
    );

    let targets = [
        ("Delta depth=1", manifest_d1.unwrap()),
        ("Delta depth=10", manifest_d10.unwrap()),
        ("Delta depth=100", manifest_d100.unwrap()),
        ("Full (split_fixed)", full_fixed.manifest_id),
        ("Full (BlobProfile)", full_profiled.manifest_id),
    ];

    for (label, manifest_id) in targets {
        for (mode_label, use_profile, gap_bytes) in [
            ("cold-lazy", false, 0u32),
            ("Profile(gap=0)", true, 0u32),
            ("Profile(gap=64K)", true, 64 * 1024u32),
        ] {
            let mut times_ms = Vec::with_capacity(TRIALS);
            let mut blob_reads_last = 0u64;
            let mut bytes_read_last = 0u64;
            let mut warm_hits_last = 0u64;

            for _ in 0..TRIALS {
                let q2 = QuiescenceDomain::new();
                let ts2 = TableSet::new(Arc::clone(&q2));
                let mm2 = MmManager::new(
                    &ts2,
                    Arc::new(ExtentPool::new()),
                    BenchPlatform::new(),
                    MmConfig::default(),
                )
                .unwrap();
                let reg2 = q2.register();
                let sr = SchemaRegistry::new();
                let clk = ClockRebase::new();

                let mut r_opts = RestoreOptions::resume(1);
                r_opts.fetch_unit_pages = 1; // isolate per-fault vs coalesced BlobProfile reads
                if use_profile {
                    r_opts.preload_profile = Some(profile.clone());
                    r_opts.preload_max_gap_bytes = gap_bytes;
                }

                let t0 = Instant::now();
                let rest = {
                    let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget;
                        0] = [];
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
                    SnapshotEngine::restore_snapshot(&store, &manifest_id, r_opts, &mut r_in)
                        .unwrap()
                };

                let ras = rest.restored_spaces[0].1;
                let mut page_out = [0u8; PAGE_SIZE];
                for &hp in &hot_pages {
                    mm2.copy_in(ras, va + hp * PAGE_SIZE_U64, &mut page_out)
                        .unwrap();
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
                times_ms.push(elapsed_ms);

                let ondemand_reads: u64 = rest.backings.iter().map(|b| b.stats().blob_reads).sum();
                let ondemand_bytes: u64 = rest.backings.iter().map(|b| b.stats().bytes_read).sum();
                let warm_hits: u64 = rest
                    .backings
                    .iter()
                    .map(|b| b.stats().warm_cache_hits)
                    .sum();
                blob_reads_last = rest.preload_report.blob_reads + ondemand_reads;
                bytes_read_last = rest.preload_report.bytes_read + ondemand_bytes;
                warm_hits_last = warm_hits;

                let _ = mm2.destroy_address_space(&reg2, ras);
            }

            let (med, mn, mx) = median_f64(&mut times_ms);
            println!(
                "{:<22} | {:<15} | {:>8.3} ms | [{:>5.3}..{:>5.3}] | {:>10} | {:>10} | {:>8}",
                label, mode_label, med, mn, mx, blob_reads_last, bytes_read_last, warm_hits_last
            );
        }
    }
}

// ===========================================================================
// Bench 3: STW Pause Latency Breakdown vs Async Background Commit
// ===========================================================================

fn run_pause_breakdown_bench(size_mib: usize, dirty_mib: usize) {
    let total_pages = (size_mib * 1024 * 1024) / PAGE_SIZE;
    let dirty_pages = (dirty_mib * 1024 * 1024) / PAGE_SIZE;
    let va = 0x3000_0000u64;

    let mut table_us_list = Vec::with_capacity(TRIALS);
    let mut wp_us_list = Vec::with_capacity(TRIALS);
    let mut total_stw_us_list = Vec::with_capacity(TRIALS);
    let mut bg_ms_list = Vec::with_capacity(TRIALS);

    for _ in 0..TRIALS {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let mm = MmManager::new(
            &ts,
            Arc::new(ExtentPool::new()),
            BenchPlatform::new(),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();

        // Populate a 1024-row columnar table alongside guest memory.
        let tbl = ts.create_table_with_schema_version::<Task>(TableConfig::default(), 1);
        let lock = tbl.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
        let col = tbl
            .add_named_guarded_column::<BenchTaskRow>(ColumnSpec::new("bench_task"), lock.domain())
            .unwrap();
        let mut handles = Vec::with_capacity(1024);
        for i in 0..1024u64 {
            let mut d = tbl.alloc_draft(&reg).unwrap();
            col.init(
                &mut d,
                BenchTaskRow {
                    pid: i + 1,
                    ticks: i * 10,
                    flags: 0,
                    aux: i,
                },
            );
            handles.push(d.publish());
        }

        let as_h = mm.create_address_space(&reg).unwrap();
        mm.mmap_anonymous(
            &reg,
            as_h,
            va,
            (total_pages as u64) * PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        let mut buf = [0u8; PAGE_SIZE];
        for p in 0..total_pages {
            fill_page(7, p as u64, &mut buf);
            mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                .unwrap();
        }

        let tbl_src = TableSource::new("bench_tasks", &tbl);
        let input = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: None,
            mm: Some(&mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[],
            tables: &[&tbl_src],
            secrets_provider: None,
        };
        let mut lineage = SnapshotLineage::new();

        // Baseline Full snapshot.
        let _ = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
            &mut lineage,
            |_| {},
        )
        .unwrap();

        // Mutate 32 table rows + `dirty_mib` MiB of guest memory.
        for i in 0..32usize {
            let mut g = lock.write(&tbl, handles[i * 32]).unwrap();
            g.write(&col).ticks += 1;
        }
        for p in 0..dirty_pages {
            fill_page(8, p as u64, &mut buf);
            mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, &buf)
                .unwrap();
        }

        // Measure STW pause vs async background commit!
        let frozen = SnapshotEngine::prepare_snapshot_stw(
            &input,
            CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
            &lineage,
            |_| {},
        )
        .unwrap();
        let committed = frozen.commit_to_store(&store).unwrap();

        table_us_list.push((committed.stats.table_dump_ns as f64) / 1_000.0);
        wp_us_list.push((committed.stats.write_protect_ns as f64) / 1_000.0);
        total_stw_us_list.push((committed.stats.stw_pause_ns as f64) / 1_000.0);
        bg_ms_list.push((committed.stats.background_commit_ns as f64) / 1_000_000.0);

        mm.destroy_address_space(&reg, as_h).unwrap();
    }

    let (t_med, _, _) = median_f64(&mut table_us_list);
    let (wp_med, _, _) = median_f64(&mut wp_us_list);
    let (stw_med, stw_min, stw_max) = median_f64(&mut total_stw_us_list);
    let (bg_med, bg_min, bg_max) = median_f64(&mut bg_ms_list);
    let pause_pct = (stw_med / (stw_med + bg_med * 1000.0)) * 100.0;

    println!(
        "{:>4} MiB | {:>5} MiB | {:>9.1} us | {:>10.1} us | {:>9.1} us [{:.1}..{:.1}] | {:>7.2} ms [{:.2}..{:.2}] | {:>5.1}%",
        size_mib,
        dirty_mib,
        t_med,
        wp_med,
        stw_med,
        stw_min,
        stw_max,
        bg_med,
        bg_min,
        bg_max,
        pause_pct
    );
}

// ===========================================================================
// Bench 4: STW pause and manifest size with one live task
// ===========================================================================

const TASK_TRIALS: usize = 15;

fn run_live_task_bench(label: &str, signal_state: bool) {
    let mut stw_us_list = Vec::with_capacity(TASK_TRIALS);
    let mut manifest_bytes = 0usize;
    let va = 0x4000_0000u64;

    for _ in 0..TASK_TRIALS {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
        let stw = StopTheWorldCoordinator::new();
        let mm = MmManager::new(
            &ts,
            Arc::new(ExtentPool::new()),
            BenchPlatform::new(),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();

        let as_h = mm.create_address_space(&reg).unwrap();
        mm.mmap_anonymous(
            &reg,
            as_h,
            va,
            PAGE_SIZE_U64,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        mm.copy_out(as_h, va, &[7u8; PAGE_SIZE]).unwrap();

        let spawned = tasks
            .spawn_init_process(
                &reg,
                TaskHandleSet {
                    address_space: as_h,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        let mut owner = spawned.owner;
        if signal_state {
            let tg = spawned.thread_group;
            for signo in 1..=16 {
                if signo == 9 {
                    continue;
                }
                let act = KernelSigAction {
                    handler: 0x40_1000 + signo as u64,
                    flags: 0x0400_0000,
                    restorer: 0x40_2000,
                    mask: SigSet::of(SIGUSR1),
                };
                tasks.sigaction(tg, signo, Some(act), &reg).unwrap();
            }
            let blocked = SigSet(SigSet::of(SIGUSR1).0 | SigSet::of(SIGUSR2).0 | SigSet::of(40).0);
            tasks
                .sigprocmask(&mut owner, SIG_BLOCK, Some(blocked))
                .unwrap();
            tasks
                .queue_task_signal(spawned.task, SIGUSR1, SigInfo::default(), &reg)
                .unwrap();
            let info = SigInfo {
                code: -1,
                ..SigInfo::default()
            };
            tasks.queue_group_signal(tg, SIGUSR2, info, &reg).unwrap();
            for _ in 0..8 {
                tasks.queue_group_signal(tg, 40, info, &reg).unwrap();
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let t_tasks = Arc::clone(&tasks);
        let t_q = Arc::clone(&q);
        let t_stop = Arc::clone(&stop);
        let runner = thread::spawn(move || {
            let mut reg = t_q.register();
            while !t_stop.load(Ordering::Acquire) {
                let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
                thread::sleep(Duration::from_micros(200));
            }
            let _ = t_tasks.exit_task(owner, 0, &reg);
        });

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
        let mut lineage = SnapshotLineage::new();
        let committed = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
            &mut lineage,
            |_| {},
        )
        .unwrap();
        assert_eq!(committed.manifest.live_tasks.len(), 1);
        stw_us_list.push((committed.stats.stw_pause_ns as f64) / 1_000.0);
        manifest_bytes = committed.manifest.encode().unwrap().len();

        stop.store(true, Ordering::Release);
        runner.join().unwrap();
        mm.destroy_address_space(&reg, as_h).unwrap();
    }

    let (med, min, max) = median_f64(&mut stw_us_list);
    println!("{label:<34} | {med:>7.1} us [{min:.1}..{max:.1}] | {manifest_bytes:>9}");
}

// ===========================================================================
// Bench 5: clean MAP_PRIVATE file pages (issue 347)
// ===========================================================================

fn run_private_file_bench(pages: usize) {
    let mut stw_us_list = Vec::with_capacity(TASK_TRIALS);
    let mut pwrite_us_list = Vec::with_capacity(TASK_TRIALS);
    let va = 0x5000_0000u64;
    let len = pages * PAGE_SIZE;

    for _ in 0..TASK_TRIALS {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let mm = MmManager::new(
            &ts,
            Arc::new(ExtentPool::new()),
            BenchPlatform::new(),
            MmConfig::default(),
        )
        .unwrap();
        let reg = q.register();
        let as_h = mm.create_address_space(&reg).unwrap();
        let fc = mm.create_file_content(&reg).unwrap();
        mm.write_file(fc, 0, &vec![1u8; len]).unwrap();
        mm.mmap_file(
            &reg,
            as_h,
            va,
            len as u64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        let mut buf = vec![0u8; len];
        mm.copy_in(as_h, va, &mut buf).unwrap();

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
        let committed = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
            &mut SnapshotLineage::new(),
            |_| {},
        )
        .unwrap();
        stw_us_list.push((committed.stats.stw_pause_ns as f64) / 1_000.0);

        let data = vec![2u8; len];
        let t0 = Instant::now();
        mm.write_file(fc, 0, &data).unwrap();
        pwrite_us_list.push(t0.elapsed().as_secs_f64() * 1e6);

        mm.destroy_address_space(&reg, as_h).unwrap();
        let _ = mm.destroy_file_content(&reg, fc);
    }

    let (s_med, s_min, s_max) = median_f64(&mut stw_us_list);
    let (w_med, w_min, w_max) = median_f64(&mut pwrite_us_list);
    println!(
        "{:<8} | {s_med:>7.1} us [{s_min:.1}..{s_max:.1}] | {w_med:>8.1} us [{w_min:.1}..{w_max:.1}]",
        format!("{} KiB", len / 1024)
    );
}

// ===========================================================================
// Bench 6: Shared anonymous memory across a restore
// ===========================================================================

const SHARED_ANON_TRIALS: usize = 5;
const SHARED_ANON_BASE_SEED: u64 = 0x449;

struct CountingBlobStore<S> {
    inner: S,
    bytes_read: AtomicU64,
    bytes_written: AtomicU64,
}

impl<S> CountingBlobStore<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            bytes_read: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.bytes_read.store(0, Ordering::Relaxed);
        self.bytes_written.store(0, Ordering::Relaxed);
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.bytes_read.load(Ordering::Relaxed),
            self.bytes_written.load(Ordering::Relaxed),
        )
    }
}

impl<S: BlobStore> BlobStore for CountingBlobStore<S> {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let meta = self.inner.put(id, data)?;
        self.bytes_written
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        let out = self.inner.get(id)?;
        self.bytes_read
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        Ok(out)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let out = self.inner.get_range(id, offset, len)?;
        self.bytes_read
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        Ok(out)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        self.inner.get_range_into(id, offset, dst)?;
        self.bytes_read
            .fetch_add(dst.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn ranges_are_local(&self) -> bool {
        self.inner.ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

fn first_page_byte(seed_a: u64, page: u64) -> u8 {
    let mut x = seed_a
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(page.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ 0x55aa_55aa_aa55_aa55;
    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
    x.to_le_bytes()[0]
}

fn median_u64(vals: &mut [u64]) -> u64 {
    vals.sort_unstable();
    vals[vals.len() / 2]
}

#[derive(Copy, Clone)]
enum MappingKindBench {
    SharedAnon,
    SharedAnonUnforked,
    PrivateAnon,
}

impl MappingKindBench {
    fn label(self) -> &'static str {
        match self {
            Self::SharedAnon => "shared-anon",
            Self::SharedAnonUnforked => "shared-anon (unforked)",
            Self::PrivateAnon => "private-anon",
        }
    }
}

struct RestoreBenchRow {
    label: String,
    restore_ms: (f64, f64, f64),
    restore_read_b: Option<u64>,
    resident_frames: u64,
    touch_ms: Option<(f64, f64, f64)>,
    restore_plus_touch_ms: Option<(f64, f64, f64)>,
}

struct SharedAnonManifestStats {
    size_mib: usize,
    object_count: usize,
    total_bytes: u64,
    total_vmas: usize,
    backed_vmas: usize,
    gap_vmas: usize,
}

struct DeltaBenchRow {
    label: String,
    workload: &'static str,
    stw_ms: (f64, f64, f64),
    commit_ms: (f64, f64, f64),
    read_b: u64,
    write_b: u64,
}

fn populate_space_for_shared_anon_bench(
    mm: &MmManager<BenchPlatform>,
    reg: &rvisor_kernel_table::RegisteredThread,
    as_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    va: u64,
    total_pages: usize,
    resident_pages: &[u64],
    kind: MappingKindBench,
) {
    let flags = match kind {
        MappingKindBench::SharedAnon | MappingKindBench::SharedAnonUnforked => {
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED
        }
        MappingKindBench::PrivateAnon => MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    };
    mm.mmap_anonymous(
        reg,
        as_h,
        va,
        (total_pages as u64) * PAGE_SIZE_U64,
        rw_prot(),
        flags,
    )
    .unwrap();
    if matches!(kind, MappingKindBench::SharedAnon) {
        let slice = mm.pool().alloc_extent(total_pages as u32).unwrap();
        mm.map_shared_anon_slice(as_h, va, slice).unwrap();
        mm.pool().release_range(slice).unwrap();
    }
    let mut buf = [0u8; PAGE_SIZE];
    for &p in resident_pages {
        fill_page(SHARED_ANON_BASE_SEED, p, &mut buf);
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &buf).unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_full_pages(
    mm: &MmManager<BenchPlatform>,
    as_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    va: u64,
    total_pages: usize,
    resident_pages: &[u64],
    sparse: bool,
    kind: MappingKindBench,
    label: &str,
) {
    let mut expected = [0u8; PAGE_SIZE];
    let mut actual = [0u8; PAGE_SIZE];
    for &p in resident_pages {
        fill_page(SHARED_ANON_BASE_SEED, p, &mut expected);
        mm.copy_in(as_h, va + p * PAGE_SIZE_U64, &mut actual)
            .unwrap();
        if actual != expected {
            eprintln!("verify failed: data mismatch on page {p} in {label}");
            std::process::exit(1);
        }
    }
    if sparse {
        let zero = [0u8; PAGE_SIZE];
        for &p in resident_pages {
            let next = p + 1;
            if (next as usize) < total_pages {
                mm.copy_in(as_h, va + next * PAGE_SIZE_U64, &mut actual)
                    .unwrap();
                if actual != zero {
                    eprintln!("verify failed: non-zero untouched page {next} in {label}");
                    std::process::exit(1);
                }
            }
        }
        if matches!(kind, MappingKindBench::SharedAnonUnforked) {
            // `resident_pages` steps by 100 while `MmConfig::default()` faults aligned
            // 16-page windows `[p & !15 .. (p & !15) + 16)`, so `p + 50` always lands in
            // an unbacked demand-zero gap between windows (or in the trailing gap).
            for &p in resident_pages {
                let gap = p + 50;
                if (gap as usize) < total_pages {
                    mm.copy_in(as_h, va + gap * PAGE_SIZE_U64, &mut actual)
                        .unwrap();
                    if actual != zero {
                        eprintln!("verify failed: non-zero unbacked gap page {gap} in {label}");
                        std::process::exit(1);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_post_restore_delta(
    store: &Arc<dyn BlobStore>,
    counting: &CountingBlobStore<LocalDirStore>,
    manifest_id: &BlobId,
    va: u64,
    rewritten_pages: &[u64],
    rewrite_seed: Option<u64>,
    rewrite_buf: &mut [u8; PAGE_SIZE],
    label: &str,
) -> (f64, f64, u64, u64) {
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let stw2 = StopTheWorldCoordinator::new();
    let pool2 = Arc::new(ExtentPool::new());
    let mm2 = MmManager::new(
        &ts2,
        Arc::clone(&pool2),
        BenchPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();

    let rest = {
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
        SnapshotEngine::restore_snapshot(store, manifest_id, RestoreOptions::resume(1), &mut r_in)
            .unwrap()
    };
    let ras = rest.restored_spaces[0].1;
    let mut lineage = rest.lineage;
    let cap_in = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, ras)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    let expected_mem_written = if let Some(seed) = rewrite_seed {
        for &p in rewritten_pages {
            fill_page(seed, p, rewrite_buf);
            mm2.copy_out(ras, va + p * PAGE_SIZE_U64, rewrite_buf)
                .unwrap();
        }
        (rewritten_pages.len() as u64) * PAGE_SIZE_U64
    } else {
        0
    };

    counting.reset();
    let mut opts = CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64);
    opts.filter_false_dirty = true;
    let delta =
        SnapshotEngine::capture_snapshot(&cap_in, store, opts, &mut lineage, |_| {}).unwrap();
    let (read_b, write_b) = counting.snapshot();
    if delta.stats.memory_data_bytes_written != expected_mem_written {
        let kind_label = if rewrite_seed.is_some() {
            "1% delta"
        } else {
            "empty delta"
        };
        eprintln!(
            "verify failed: {kind_label} wrote {} memory bytes, expected {expected_mem_written} in {label}",
            delta.stats.memory_data_bytes_written
        );
        std::process::exit(1);
    }

    let stw_ms = (delta.stats.stw_pause_ns as f64) / 1_000_000.0;
    let commit_ms = (delta.stats.background_commit_ns as f64) / 1_000_000.0;

    for (_, as_h) in rest.restored_spaces {
        mm2.destroy_address_space(&reg2, as_h).unwrap();
    }
    for fc in rest.lazy_backing_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    drop(mm2);
    assert_eq!(pool2.live_frames(), 0);

    (stw_ms, commit_ms, read_b, write_b)
}

fn run_shared_anon_case(
    size_mib: usize,
    sparse: bool,
    kind: MappingKindBench,
) -> (
    RestoreBenchRow,
    DeltaBenchRow,
    DeltaBenchRow,
    SharedAnonManifestStats,
) {
    let total_pages = (size_mib * 1024 * 1024) / PAGE_SIZE;
    let va = 0x1000_0000u64;
    let step = if sparse { 100usize } else { 1usize };
    let resident_pages: Vec<u64> = (0..total_pages as u64).step_by(step).collect();
    let rewritten_pages: Vec<u64> = resident_pages.iter().copied().step_by(100).collect();
    let density = if sparse { "sparse" } else { "dense " };
    let label = format!("{size_mib:>4} MiB {density} {}", kind.label());

    let _tmp = TempDirGuard::new("shared-anon");
    let counting = Arc::new(CountingBlobStore::new(
        LocalDirStore::open(&_tmp.0).unwrap(),
    ));
    let store: Arc<dyn BlobStore> = counting.clone();

    let (manifest_id, manifest_stats) = {
        let q = QuiescenceDomain::new();
        let ts = TableSet::new(Arc::clone(&q));
        let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let pool = Arc::new(ExtentPool::new());
        let mm_cfg = if sparse && matches!(kind, MappingKindBench::PrivateAnon) {
            MmConfig {
                fault_around_pages: 1,
                fault_around_max_pages: 1,
                ..MmConfig::default()
            }
        } else {
            MmConfig::default()
        };
        let mm = MmManager::new(&ts, Arc::clone(&pool), BenchPlatform::new(), mm_cfg).unwrap();
        let reg = q.register();
        let as_h = mm.create_address_space(&reg).unwrap();
        populate_space_for_shared_anon_bench(
            &mm,
            &reg,
            as_h,
            va,
            total_pages,
            &resident_pages,
            kind,
        );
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
        let mut lineage = SnapshotLineage::new();
        let committed = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
            &mut lineage,
            |_| {},
        )
        .unwrap();
        let shared_fcs: Vec<_> = committed
            .manifest
            .file_contents
            .iter()
            .filter(|fc| is_shared_anon_object_id(fc.object_id))
            .collect();
        let vmas = &committed.manifest.memory_spaces[0].vmas;
        let backed_vmas = vmas
            .iter()
            .filter(|v| v.file_object_id.is_some_and(is_shared_anon_object_id))
            .count();
        let gap_vmas = vmas.iter().filter(|v| v.file_object_id.is_none()).count();
        let stats = SharedAnonManifestStats {
            size_mib,
            object_count: shared_fcs.len(),
            total_bytes: shared_fcs.iter().map(|fc| fc.size).sum(),
            total_vmas: vmas.len(),
            backed_vmas,
            gap_vmas,
        };
        mm.destroy_address_space(&reg, as_h).unwrap();
        drop(mm);
        assert_eq!(pool.live_frames(), 0);
        (committed.manifest_id, stats)
    };

    let mut restore_ms_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut restore_read_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut resident_frames_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut touch_ms_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut rest_plus_touch_ms_list = Vec::with_capacity(SHARED_ANON_TRIALS);

    let mut delta0_stw_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut delta0_commit_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut delta0_read_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut delta0_write_list = Vec::with_capacity(SHARED_ANON_TRIALS);

    let mut delta1_stw_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut delta1_commit_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut delta1_read_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut delta1_write_list = Vec::with_capacity(SHARED_ANON_TRIALS);

    let mut rewrite_buf = [0u8; PAGE_SIZE];

    for trial in 0..SHARED_ANON_TRIALS {
        {
            let q2 = QuiescenceDomain::new();
            let ts2 = TableSet::new(Arc::clone(&q2));
            let pool2 = Arc::new(ExtentPool::new());
            let mm2 = MmManager::new(
                &ts2,
                Arc::clone(&pool2),
                BenchPlatform::new(),
                MmConfig::default(),
            )
            .unwrap();
            let reg2 = q2.register();
            let sr = SchemaRegistry::new();
            let clk = ClockRebase::new();
            let frames_before = pool2.live_frames();
            counting.reset();

            let t0 = Instant::now();
            let rest = {
                let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] =
                    [];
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
                SnapshotEngine::restore_snapshot(
                    &store,
                    &manifest_id,
                    RestoreOptions::resume(1),
                    &mut r_in,
                )
                .unwrap()
            };
            let restore_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            let (restore_read_b, _) = counting.snapshot();
            let resident_frames = (pool2.live_frames() - frames_before) as u64;
            let ras = rest.restored_spaces[0].1;

            let t_touch = Instant::now();
            let mut b = [0u8; 1];
            let mut mismatches = 0usize;
            for &p in &resident_pages {
                mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut b).unwrap();
                if b[0] != first_page_byte(SHARED_ANON_BASE_SEED, p) {
                    mismatches += 1;
                }
            }
            let touch_ms = t_touch.elapsed().as_secs_f64() * 1_000.0;
            if mismatches != 0 {
                eprintln!("verify failed: {mismatches} mismatched bytes in {label}");
                std::process::exit(1);
            }
            if trial == 0 {
                verify_full_pages(
                    &mm2,
                    ras,
                    va,
                    total_pages,
                    &resident_pages,
                    sparse,
                    kind,
                    &label,
                );
            }

            restore_ms_list.push(restore_ms);
            restore_read_list.push(restore_read_b);
            resident_frames_list.push(resident_frames);
            touch_ms_list.push(touch_ms);
            rest_plus_touch_ms_list.push(restore_ms + touch_ms);

            for (_, as_h) in rest.restored_spaces {
                mm2.destroy_address_space(&reg2, as_h).unwrap();
            }
            for fc in rest.lazy_backing_files {
                mm2.destroy_file_content(&reg2, fc).unwrap();
            }
            drop(mm2);
            assert_eq!(pool2.live_frames(), 0);
        }

        let (d0_stw, d0_commit, d0_read_b, d0_write_b) = run_post_restore_delta(
            &store,
            &counting,
            &manifest_id,
            va,
            &rewritten_pages,
            None,
            &mut rewrite_buf,
            &label,
        );
        delta0_stw_list.push(d0_stw);
        delta0_commit_list.push(d0_commit);
        delta0_read_list.push(d0_read_b);
        delta0_write_list.push(d0_write_b);

        let (d1_stw, d1_commit, d1_read_b, d1_write_b) = run_post_restore_delta(
            &store,
            &counting,
            &manifest_id,
            va,
            &rewritten_pages,
            Some(1000 + trial as u64),
            &mut rewrite_buf,
            &label,
        );
        delta1_stw_list.push(d1_stw);
        delta1_commit_list.push(d1_commit);
        delta1_read_list.push(d1_read_b);
        delta1_write_list.push(d1_write_b);
    }

    (
        RestoreBenchRow {
            label: label.clone(),
            restore_ms: median_f64(&mut restore_ms_list),
            restore_read_b: Some(median_u64(&mut restore_read_list)),
            resident_frames: median_u64(&mut resident_frames_list),
            touch_ms: Some(median_f64(&mut touch_ms_list)),
            restore_plus_touch_ms: Some(median_f64(&mut rest_plus_touch_ms_list)),
        },
        DeltaBenchRow {
            label: label.clone(),
            workload: "nothing written",
            stw_ms: median_f64(&mut delta0_stw_list),
            commit_ms: median_f64(&mut delta0_commit_list),
            read_b: median_u64(&mut delta0_read_list),
            write_b: median_u64(&mut delta0_write_list),
        },
        DeltaBenchRow {
            label,
            workload: "1% rewritten",
            stw_ms: median_f64(&mut delta1_stw_list),
            commit_ms: median_f64(&mut delta1_commit_list),
            read_b: median_u64(&mut delta1_read_list),
            write_b: median_u64(&mut delta1_write_list),
        },
        manifest_stats,
    )
}

fn run_extent_alloc_calibration(size_mib: usize) -> RestoreBenchRow {
    let total_pages = ((size_mib * 1024 * 1024) / PAGE_SIZE) as u32;
    let label = format!("{size_mib:>4} MiB alloc_extent (cal)");
    let mut ms_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    for _ in 0..SHARED_ANON_TRIALS {
        let pool = ExtentPool::new();
        let t0 = Instant::now();
        let slice = pool.alloc_extent(total_pages).unwrap();
        let alloc_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        pool.release_range(slice).unwrap();
        ms_list.push(alloc_ms);
        assert_eq!(pool.live_frames(), 0);
    }
    RestoreBenchRow {
        label,
        restore_ms: median_f64(&mut ms_list),
        restore_read_b: None,
        resident_frames: u64::from(total_pages),
        touch_ms: None,
        restore_plus_touch_ms: None,
    }
}

fn run_shared_anon_never_restored_delta(
    size_mib: usize,
    sparse: bool,
) -> (DeltaBenchRow, DeltaBenchRow, DeltaBenchRow) {
    let total_pages = (size_mib * 1024 * 1024) / PAGE_SIZE;
    let va = 0x1000_0000u64;
    let step = if sparse { 100usize } else { 1usize };
    let resident_pages: Vec<u64> = (0..total_pages as u64).step_by(step).collect();
    let rewritten_pages: Vec<u64> = resident_pages.iter().copied().step_by(100).collect();
    let density = if sparse { "sparse" } else { "dense " };
    let live_label = format!("{size_mib:>4} MiB {density} shared-anon (live)");
    let stop_label = format!("{size_mib:>4} MiB {density} shared-anon (stop)");

    let _tmp = TempDirGuard::new("shared-anon-live");
    let counting = Arc::new(CountingBlobStore::new(
        LocalDirStore::open(&_tmp.0).unwrap(),
    ));
    let store: Arc<dyn BlobStore> = counting.clone();

    let mut d0_stw_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut d0_commit_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut d0_read_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut d0_write_list = Vec::with_capacity(SHARED_ANON_TRIALS);

    let mut d1_stw_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut d1_commit_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut d1_read_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut d1_write_list = Vec::with_capacity(SHARED_ANON_TRIALS);

    let mut stop_stw_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut stop_commit_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut stop_read_list = Vec::with_capacity(SHARED_ANON_TRIALS);
    let mut stop_write_list = Vec::with_capacity(SHARED_ANON_TRIALS);

    let mut rewrite_buf = [0u8; PAGE_SIZE];

    for trial in 0..SHARED_ANON_TRIALS {
        // 1. Live delta: nothing written after fresh Full.
        {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
            let stw = StopTheWorldCoordinator::new();
            let pool = Arc::new(ExtentPool::new());
            let mm = MmManager::new(
                &ts,
                Arc::clone(&pool),
                BenchPlatform::new(),
                MmConfig::default(),
            )
            .unwrap();
            let reg = q.register();
            let as_h = mm.create_address_space(&reg).unwrap();
            populate_space_for_shared_anon_bench(
                &mm,
                &reg,
                as_h,
                va,
                total_pages,
                &resident_pages,
                MappingKindBench::SharedAnon,
            );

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
            let mut lineage = SnapshotLineage::new();
            let _full = SnapshotEngine::capture_snapshot(
                &input,
                &store,
                CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
                &mut lineage,
                |_| {},
            )
            .unwrap();

            counting.reset();
            let mut d_opts = CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64);
            d_opts.filter_false_dirty = true;
            let d = SnapshotEngine::capture_snapshot(&input, &store, d_opts, &mut lineage, |_| {})
                .unwrap();
            let (read_b, write_b) = counting.snapshot();
            if d.stats.memory_data_bytes_written != 0 {
                eprintln!(
                    "verify failed: live empty delta wrote {} memory bytes in {live_label}",
                    d.stats.memory_data_bytes_written
                );
                std::process::exit(1);
            }
            d0_stw_list.push((d.stats.stw_pause_ns as f64) / 1_000_000.0);
            d0_commit_list.push((d.stats.background_commit_ns as f64) / 1_000_000.0);
            d0_read_list.push(read_b);
            d0_write_list.push(write_b);

            mm.destroy_address_space(&reg, as_h).unwrap();
            drop(mm);
            assert_eq!(pool.live_frames(), 0);
        }

        // 2. Live delta: 1% rewritten after fresh Full.
        {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
            let stw = StopTheWorldCoordinator::new();
            let pool = Arc::new(ExtentPool::new());
            let mm = MmManager::new(
                &ts,
                Arc::clone(&pool),
                BenchPlatform::new(),
                MmConfig::default(),
            )
            .unwrap();
            let reg = q.register();
            let as_h = mm.create_address_space(&reg).unwrap();
            populate_space_for_shared_anon_bench(
                &mm,
                &reg,
                as_h,
                va,
                total_pages,
                &resident_pages,
                MappingKindBench::SharedAnon,
            );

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
            let mut lineage = SnapshotLineage::new();
            let _full = SnapshotEngine::capture_snapshot(
                &input,
                &store,
                CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
                &mut lineage,
                |_| {},
            )
            .unwrap();

            for &p in &rewritten_pages {
                fill_page(2000 + trial as u64, p, &mut rewrite_buf);
                mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &rewrite_buf)
                    .unwrap();
            }
            let expected_mem_written = (rewritten_pages.len() as u64) * PAGE_SIZE_U64;

            counting.reset();
            let mut d_opts = CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64);
            d_opts.filter_false_dirty = true;
            let d = SnapshotEngine::capture_snapshot(&input, &store, d_opts, &mut lineage, |_| {})
                .unwrap();
            let (read_b, write_b) = counting.snapshot();
            if d.stats.memory_data_bytes_written != expected_mem_written {
                eprintln!(
                    "verify failed: live 1% delta wrote {} memory bytes, expected {expected_mem_written} in {live_label}",
                    d.stats.memory_data_bytes_written
                );
                std::process::exit(1);
            }
            d1_stw_list.push((d.stats.stw_pause_ns as f64) / 1_000_000.0);
            d1_commit_list.push((d.stats.background_commit_ns as f64) / 1_000_000.0);
            d1_read_list.push(read_b);
            d1_write_list.push(write_b);

            mm.destroy_address_space(&reg, as_h).unwrap();
            drop(mm);
            assert_eq!(pool.live_frames(), 0);
        }

        // 3. Stop-style Full capture (world stays stopped through commit).
        {
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
            let stw = StopTheWorldCoordinator::new();
            let pool = Arc::new(ExtentPool::new());
            let mm = MmManager::new(
                &ts,
                Arc::clone(&pool),
                BenchPlatform::new(),
                MmConfig::default(),
            )
            .unwrap();
            let reg = q.register();
            let as_h = mm.create_address_space(&reg).unwrap();
            populate_space_for_shared_anon_bench(
                &mm,
                &reg,
                as_h,
                va,
                total_pages,
                &resident_pages,
                MappingKindBench::SharedAnon,
            );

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
            let lineage = SnapshotLineage::new();
            let mut stop_opts = CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64);
            stop_opts.world_stays_stopped_through_commit = true;

            counting.reset();
            let (frozen, stopped) = SnapshotEngine::prepare_snapshot_stopped(
                &input,
                stop_opts,
                &lineage,
                |_| {},
                || Ok(()),
            )
            .unwrap();
            let d = frozen.commit_to_store(&store).unwrap();
            let _ = stopped.resume();
            let (read_b, write_b) = counting.snapshot();

            stop_stw_list.push((d.stats.stw_pause_ns as f64) / 1_000_000.0);
            stop_commit_list.push((d.stats.background_commit_ns as f64) / 1_000_000.0);
            stop_read_list.push(read_b);
            stop_write_list.push(write_b);

            mm.destroy_address_space(&reg, as_h).unwrap();
            drop(mm);
            assert_eq!(pool.live_frames(), 0);
        }
    }

    (
        DeltaBenchRow {
            label: live_label.clone(),
            workload: "nothing written",
            stw_ms: median_f64(&mut d0_stw_list),
            commit_ms: median_f64(&mut d0_commit_list),
            read_b: median_u64(&mut d0_read_list),
            write_b: median_u64(&mut d0_write_list),
        },
        DeltaBenchRow {
            label: live_label,
            workload: "1% rewritten",
            stw_ms: median_f64(&mut d1_stw_list),
            commit_ms: median_f64(&mut d1_commit_list),
            read_b: median_u64(&mut d1_read_list),
            write_b: median_u64(&mut d1_write_list),
        },
        DeltaBenchRow {
            label: stop_label,
            workload: "full (stop)",
            stw_ms: median_f64(&mut stop_stw_list),
            commit_ms: median_f64(&mut stop_commit_list),
            read_b: median_u64(&mut stop_read_list),
            write_b: median_u64(&mut stop_write_list),
        },
    )
}

fn run_shared_anon_section() {
    let mut restore_rows = Vec::new();
    let mut delta_rows = Vec::new();
    let mut unforked_manifests = Vec::new();

    for size_mib in [16usize, 256, 1024] {
        for sparse in [false, true] {
            let (r_shared, d0_shared, d1_shared, _) =
                run_shared_anon_case(size_mib, sparse, MappingKindBench::SharedAnon);
            let (r_priv, d0_priv, d1_priv, _) =
                run_shared_anon_case(size_mib, sparse, MappingKindBench::PrivateAnon);
            let (d0_live, d1_live, d_stop) = run_shared_anon_never_restored_delta(size_mib, sparse);
            restore_rows.push(r_shared);
            restore_rows.push(r_priv);
            delta_rows.push(d0_shared);
            delta_rows.push(d1_shared);
            delta_rows.push(d0_priv);
            delta_rows.push(d1_priv);
            delta_rows.push(d0_live);
            delta_rows.push(d1_live);
            delta_rows.push(d_stop);
            if sparse && matches!(size_mib, 16 | 256) {
                let (r_unforked, d0_unforked, d1_unforked, m_stats) =
                    run_shared_anon_case(size_mib, true, MappingKindBench::SharedAnonUnforked);
                restore_rows.push(r_unforked);
                delta_rows.push(d0_unforked);
                delta_rows.push(d1_unforked);
                unforked_manifests.push(m_stats);
            }
        }
        restore_rows.push(run_extent_alloc_calibration(size_mib));
    }

    println!(
        "\n--- Section 6: Shared anonymous memory across a restore (LocalDirStore, {SHARED_ANON_TRIALS} trials, cold) ---"
    );
    println!(
        "Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges)."
    );
    println!(
        "{:<38} | {:<29} | {:>11} | {:>9} | {:<29} | {:<29}",
        "Case", "Restore [ms]", "RestReadB", "ResFrames", "Touch [ms]", "Restore+Touch [ms]"
    );
    println!(
        "{:-<38}-+-{:-<29}-+-{:-<11}-+-{:-<9}-+-{:-<29}-+-{:-<29}",
        "", "", "", "", "", ""
    );
    for r in &restore_rows {
        let (rm, rn, rx) = r.restore_ms;
        match (r.restore_read_b, r.touch_ms, r.restore_plus_touch_ms) {
            (Some(read_b), Some((tm, tn, tx)), Some((sm, sn, sx))) => {
                println!(
                    "{:<38} | {:>8.3} [{:>8.3}..{:>8.3}] | {:>11} | {:>9} | {:>8.3} [{:>8.3}..{:>8.3}] | {:>8.3} [{:>8.3}..{:>8.3}]",
                    r.label, rm, rn, rx, read_b, r.resident_frames, tm, tn, tx, sm, sn, sx
                );
            }
            _ => {
                println!(
                    "{:<38} | {:>8.3} [{:>8.3}..{:>8.3}] | {:>11} | {:>9} | {:<29} | {:<29}",
                    r.label, rm, rn, rx, "-", r.resident_frames, "-", "-"
                );
            }
        }
    }
    println!(
        "Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one."
    );
    for m in &unforked_manifests {
        let vma_bytes = (m.size_mib as u64) * 1024 * 1024;
        let pct = (m.total_bytes as f64) * 100.0 / (vma_bytes as f64);
        println!(
            "Unforked manifest ({:>3} MiB sparse): {} shared-anon objects, total {} B ({} pages, {:.1}% of {} MiB); {} VMAs ({} backed, {} demand-zero gaps)",
            m.size_mib,
            m.object_count,
            m.total_bytes,
            m.total_bytes / PAGE_SIZE_U64,
            pct,
            m.size_mib,
            m.total_vmas,
            m.backed_vmas,
            m.gap_vmas,
        );
    }

    println!(
        "\n--- Section 6b: Delta after restore (LocalDirStore, {SHARED_ANON_TRIALS} trials, filter_false_dirty=on) ---"
    );
    println!(
        "Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping."
    );
    println!(
        "Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established."
    );
    println!(
        "{:<38} | {:<15} | {:<29} | {:<29} | {:>11} | {:>11}",
        "Case", "Workload", "STW Pause [ms]", "Commit [ms]", "ReadB", "WriteB"
    );
    println!(
        "{:-<38}-+-{:-<15}-+-{:-<29}-+-{:-<29}-+-{:-<11}-+-{:-<11}",
        "", "", "", "", "", ""
    );
    for d in &delta_rows {
        let (sm, sn, sx) = d.stw_ms;
        let (cm, cn, cx) = d.commit_ms;
        println!(
            "{:<38} | {:<15} | {:>8.3} [{:>8.3}..{:>8.3}] | {:>8.3} [{:>8.3}..{:>8.3}] | {:>11} | {:>11}",
            d.label, d.workload, sm, sn, sx, cm, cn, cx, d.read_b, d.write_b
        );
    }
}

fn main() {
    static HOST: OnceLock<BenchHost> = OnceLock::new();
    let h = HOST.get_or_init(BenchHost::new);
    let _ = init_host(h);

    let selector = std::env::args()
        .skip(1)
        .find(|a| a != "--bench")
        .unwrap_or_else(|| "all".to_string());
    let run_section = |names: &[&str]| selector == "all" || names.contains(&selector.as_str());
    let known = [
        "all",
        "1",
        "write-amp",
        "2",
        "depth-restore",
        "3",
        "pause",
        "4",
        "live-task",
        "5",
        "private-file",
        "6",
        "shared-anon",
    ];
    if !known.contains(&selector.as_str()) {
        eprintln!(
            "unknown section {selector:?}; expected one of: all, 1/write-amp, 2/depth-restore, 3/pause, 4/live-task, 5/private-file, 6/shared-anon"
        );
        std::process::exit(2);
    }

    println!(
        "=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ==="
    );

    if run_section(&["1", "write-amp"]) {
        println!(
            "\n--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---"
        );
        println!(
            "{:<8} | {:<9} | {:<6} | {:>10} | {:>10} | {:>9} | {:>7} | {:>7} | {:>10} | {:<24} | {:<21}",
            "Size",
            "Pattern",
            "FDFltr",
            "ChangedB",
            "DataWrB",
            "IndexWrB",
            "TotAmp",
            "FDFltrd",
            "NodesW/Reu",
            "STW Pause (med [spread])",
            "BgCommit (med [spread])"
        );
        println!(
            "{:-<8}-+-{:-<9}-+-{:-<6}-+-{:-<10}-+-{:-<10}-+-{:-<9}-+-{:-<7}-+-{:-<7}-+-{:-<10}-+-{:-<24}-+-{:-<21}",
            "", "", "", "", "", "", "", "", "", "", ""
        );

        for size_mib in [16usize, 64] {
            for pattern in [DirtyPattern::Clustered, DirtyPattern::Scattered] {
                for filter_fd in [true, false] {
                    run_write_amp_bench(size_mib, pattern, filter_fd);
                }
            }
        }
    }

    if run_section(&["2", "depth-restore"]) {
        run_depth_restore_bench(false);
        run_depth_restore_bench(true);
    }

    if run_section(&["3", "pause"]) {
        println!(
            "\n--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---"
        );
        println!(
            "{:<8} | {:<9} | {:>12} | {:>13} | {:<26} | {:<24} | {:>6}",
            "Size",
            "Dirty",
            "TableDump",
            "WP+Freeze",
            "Total STW (med [spread])",
            "BgCommit (med [spread])",
            "Pause%"
        );
        println!(
            "{:-<8}-+-{:-<9}-+-{:-<12}-+-{:-<13}-+-{:-<26}-+-{:-<24}-+-{:-<6}",
            "", "", "", "", "", "", ""
        );
        run_pause_breakdown_bench(16, 1);
        run_pause_breakdown_bench(16, 4);
        run_pause_breakdown_bench(64, 4);
        run_pause_breakdown_bench(64, 16);
    }

    if run_section(&["4", "live-task"]) {
        println!(
            "\n--- Section 4: STW Pause & Manifest Size With One Live Task (4 KiB space, {TASK_TRIALS} trials) ---"
        );
        println!(
            "{:<34} | {:<26} | {:>9}",
            "Task", "Total STW (med [spread])", "ManifestB"
        );
        println!("{:-<34}-+-{:-<26}-+-{:-<9}", "", "", "");
        run_live_task_bench("default signal state", false);
        run_live_task_bench("15 handlers, 3 blocked, 10 pending", true);
    }

    if run_section(&["5", "private-file"]) {
        println!(
            "\n--- Section 5: Clean MAP_PRIVATE File Mapping, Then pwrite Over It ({TASK_TRIALS} trials) ---"
        );
        println!(
            "{:<8} | {:<26} | {:<28}",
            "Mapped", "Total STW (med [spread])", "First pwrite (med [spread])"
        );
        println!("{:-<8}-+-{:-<26}-+-{:-<28}", "", "", "");
        run_private_file_bench(16);
        run_private_file_bench(1024);
    }

    if run_section(&["6", "shared-anon"]) {
        run_shared_anon_section();
    }
}
