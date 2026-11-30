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

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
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

fn main() {
    static HOST: OnceLock<BenchHost> = OnceLock::new();
    let h = HOST.get_or_init(BenchHost::new);
    let _ = init_host(h);

    println!(
        "=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ==="
    );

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

    run_depth_restore_bench(false);
    run_depth_restore_bench(true);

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
