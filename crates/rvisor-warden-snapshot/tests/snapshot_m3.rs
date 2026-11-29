#![forbid(unsafe_code)]

//! Comprehensive M3 integration test suite for `rvisor-warden-snapshot`
//! (Packages S1, S4, S5a, S5b, S9 & Issue #100).

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind, LocalDirStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, LockLevel, MapSource, Platform,
    PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_table::{
    AdditiveZeroUpgrade, ColumnDescriptor, ColumnSpec, ColumnUpgradePlan, DeferredList,
    PersistError, QuiescenceDomain, TableConfig, TableSchemaDescriptor, TableSet, define_plain,
};
use rvisor_kernel_task::{
    ClockId, ClockRebase, StopTheWorldCoordinator, TaskHandleSet, TaskTables, WaitKind, WaitResult,
    WakeKind,
};
use rvisor_protocol::{HostArch, JobId, PreemptionOutcome};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, CloneContext, CloneResetHook, ExposureTracker,
    FsRootRef, GpuSnapshotMeta, HostResourceRebuilder, IdentityRewriteHook, LogicalPageRange,
    MigrationRowView, MultiHopSchemaStep, PassPolicy, PassScheduler, PassTrigger, RebuildContext,
    RestoreInput, RestoreOptions, SavedClocks, SchemaRegistry, SnapshotEngine, SnapshotError,
    SnapshotLineage, SnapshotManifest, SnapshotMode, SnapshotParts, TableSource, TableTarget,
    TransientSecretsProvider, address_space_object_id,
};

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

// ===========================================================================
// Safe (#![forbid(unsafe_code)]) SnapshotTestHost + MockPlatform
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
            *slot = self.0[i].load(Ordering::Acquire);
        }
        out
    }
}

struct HostRegionState {
    pages: Arc<Vec<AtomicPage>>,
    /// Per-4KiB-page baseline bytes for realistic `Host::dirty_pages` reporting.
    baseline: Vec<[u8; PAGE_SIZE]>,
}

struct SnapshotTestHost {
    next_region_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, HostRegionState>>,
    mono_offset_ns: AtomicU64,
    realtime_base_ns: AtomicU64,
    rng_counter: AtomicU64,
    start: Instant,
}

impl SnapshotTestHost {
    fn new() -> Self {
        Self {
            next_region_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            mono_offset_ns: AtomicU64::new(1_000_000_000_000),
            realtime_base_ns: AtomicU64::new(1_760_000_000_000_000_000),
            rng_counter: AtomicU64::new(0x1234_5678_9abc_def0),
            start: Instant::now(),
        }
    }

    fn set_clocks(&self, mono_offset_ns: u64, realtime_base_ns: u64) {
        self.mono_offset_ns.store(mono_offset_ns, Ordering::Release);
        self.realtime_base_ns
            .store(realtime_base_ns, Ordering::Release);
    }
}

impl Host for SnapshotTestHost {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let page_count = len.div_ceil(PAGE_SIZE);
        let actual_len = page_count
            .checked_mul(PAGE_SIZE)
            .ok_or(HostError::OutOfMemory)?;
        let mut pages = Vec::with_capacity(page_count);
        for _ in 0..page_count {
            pages.push(AtomicPage::new_zeroed());
        }
        let arc = Arc::new(pages);
        let base = arc.as_ptr().expose_provenance();
        let id = RegionId(self.next_region_id.fetch_add(1, Ordering::Relaxed));
        let baseline = vec![[0u8; PAGE_SIZE]; page_count];
        self.regions.lock().unwrap().insert(
            id,
            HostRegionState {
                pages: arc,
                baseline,
            },
        );
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .map(|_| ())
            .ok_or(HostError::NotFound)
    }

    fn discard_pages(
        &self,
        region: RegionId,
        page_offset: usize,
        page_count: usize,
    ) -> Result<(), HostError> {
        let regions = self.regions.lock().unwrap();
        let state = regions.get(&region).ok_or(HostError::NotFound)?;
        let pages = state
            .pages
            .get(page_offset..page_offset + page_count)
            .ok_or(HostError::InvalidArgument)?;
        for byte in pages.iter().flat_map(|p| &p.0) {
            byte.store(0, Ordering::Release);
        }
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
        let mut regions = self.regions.lock().unwrap();
        let state = regions.get_mut(&region).ok_or(HostError::NotFound)?;
        let mut dirty_count = 0usize;
        for i in 0..page_count {
            let p = page_offset + i;
            if p >= state.pages.len() {
                break;
            }
            let cur = state.pages[p].snapshot_bytes();
            if cur != state.baseline[p] {
                bitmap_out[i / 64] |= 1u64 << (i % 64);
                state.baseline[p] = cur;
                dirty_count += 1;
            }
        }
        Ok(dirty_count)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        // Deterministic-yet-unique per call PRNG (SplitMix64) for tests.
        let mut x = self
            .rng_counter
            .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        for chunk in buf.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let bytes = z.to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        let elapsed = self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.mono_offset_ns
            .load(Ordering::Acquire)
            .saturating_add(elapsed)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        let elapsed = self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.realtime_base_ns
            .load(Ordering::Acquire)
            .saturating_add(elapsed)
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

static TEST_HOST: OnceLock<SnapshotTestHost> = OnceLock::new();

fn test_host() -> &'static SnapshotTestHost {
    let h = TEST_HOST.get_or_init(SnapshotTestHost::new);
    let _ = init_host(h);
    h
}

struct MockPlatform {
    caps: PlatformCaps,
    layout: AddressSpaceLayout,
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, Prot>>>>,
}

impl MockPlatform {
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
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
        })
    }
}

impl Platform for MockPlatform {
    fn caps(&self) -> PlatformCaps {
        self.caps
    }

    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap()
            .insert(id, RwLock::new(BTreeMap::new()));
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        self.spaces
            .write()
            .unwrap()
            .remove(&space)
            .map(|_| ())
            .ok_or(PlatformError::InvalidArgument)
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let _ = src;
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        let count = at.len / self.layout.page_size;
        for i in 0..count {
            pages.insert(at.start + i * self.layout.page_size, prot);
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        let count = at.len / self.layout.page_size;
        for i in 0..count {
            let va = at.start + i * self.layout.page_size;
            if let Some(p) = pages.get_mut(&va) {
                *p = prot;
            }
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let s = spaces.get(&space).ok_or(PlatformError::InvalidArgument)?;
        let mut pages = s.write().unwrap();
        let count = at.len / self.layout.page_size;
        for i in 0..count {
            pages.remove(&(at.start + i * self.layout.page_size));
        }
        Ok(())
    }

    fn run(&self, _vcpu: VcpuId, _space: SpaceId, _regs: &mut Regs) -> Result<Exit, PlatformError> {
        Ok(Exit::Syscall)
    }

    fn get_fp_state(&self, _vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        out.fill(0);
        Ok(())
    }

    fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

/// RAII temporary directory guard (per shared-machine Test Isolation Rules).
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-snap-test-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// Plain row types for table snapshot & schema upgrade tests.
define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct WidgetRowV1 {
        pub id: u64,
        pub value: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct WidgetExtraV2 {
        pub scaled: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct WidgetExtraV3 {
        pub tag: u64,
    }
}

fn page_pattern(step: u64, page: u64) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    let mut seed = step
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(page.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ 0xa5a5_5a5a_f0f0_0f0f;
    for chunk in buf.as_chunks_mut::<8>().0 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *chunk = seed.to_le_bytes();
    }
    buf
}

fn rw_prot() -> Prot {
    Prot::READ.union(Prot::WRITE)
}

// ===========================================================================
// Test 1: SnapshotParts validation (Issue #100 owner rules)
// ===========================================================================

#[test]
fn snapshot_parts_validation_and_manifest_roundtrip() {
    let _h = test_host();

    // Missing FILESYSTEM -> rejected.
    assert!(matches!(
        SnapshotParts(0).validate(),
        Err(SnapshotError::InvalidParts(_))
    ));
    assert!(matches!(
        SnapshotParts::MEMORY.validate(),
        Err(SnapshotError::InvalidParts(_))
    ));

    // GPU without MEMORY -> MUST fail validation (Issue #100 owner decision!).
    assert!(matches!(
        SnapshotParts::FILESYSTEM
            .union(SnapshotParts::GPU)
            .validate(),
        Err(SnapshotError::InvalidParts(_))
    ));

    // Unknown bits -> rejected.
    assert!(matches!(
        SnapshotParts(SnapshotParts::FILESYSTEM.0 | (1 << 10)).validate(),
        Err(SnapshotError::InvalidParts(_))
    ));

    // Valid: FILESYSTEM alone (filesystem-only image).
    assert!(SnapshotParts::FS_ONLY.validate().is_ok());
    assert!(SnapshotParts::FS_ONLY.is_filesystem_only_image());

    // Valid: FILESYSTEM | MEMORY.
    assert!(SnapshotParts::FS_AND_MEMORY.validate().is_ok());
    assert!(!SnapshotParts::FS_AND_MEMORY.is_filesystem_only_image());

    // Valid: FILESYSTEM | MEMORY | GPU.
    assert!(SnapshotParts::ALL.validate().is_ok());

    let store = MemoryStore::new();
    let (fs_blob, _) = store.put_data(b"fs-root-data").unwrap();
    let (gpu_state_blob, _) = store.put_data(b"opaque-gpu-driver-checkpoint").unwrap();

    // Filesystem-only manifest round-trip.
    let fs_only_manifest = SnapshotManifest {
        format_version: 1,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::Arm64,
        job_id: JobId::new(1, 100),
        parts: SnapshotParts::FS_ONLY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 7,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks {
            monotonic_ns: 10,
            realtime_ns: 20,
            boottime_ns: 30,
        },
        table_entries: Vec::new(),
        memory_tree_root: None,
        memory_spaces: Vec::new(),
        file_contents: Vec::new(),
        fs_roots: vec![FsRootRef {
            mount_path: "/".into(),
            fs_kind: "extentfs".into(),
            root_blob: fs_blob,
            lease_epoch: 0,
        }],
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
    };
    let (id, _) = fs_only_manifest.commit(&store).unwrap();
    let loaded = SnapshotManifest::load(&store, &id).unwrap();
    assert_eq!(loaded, fs_only_manifest);
    assert!(loaded.parts.is_filesystem_only_image());

    // GPU flag set without gpu_meta -> rejected!
    let mut bad_gpu = fs_only_manifest.clone();
    bad_gpu.parts = SnapshotParts::ALL;
    assert!(matches!(
        bad_gpu.validate(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // GPU flag + gpu_meta -> valid & round-trips!
    let mut good_gpu = fs_only_manifest.clone();
    good_gpu.parts = SnapshotParts::ALL;
    good_gpu.gpu_meta = Some(GpuSnapshotMeta {
        card_model: "H100-SXM5-80GB".into(),
        driver_version: "560.35.03".into(),
        slice_profile: "full".into(),
        config_flags: 0x42,
        driver_state_blob: gpu_state_blob,
        gpu_memory_tree_root: None,
    });
    let (gpu_id, _) = good_gpu.commit(&store).unwrap();
    let loaded_gpu = SnapshotManifest::load(&store, &gpu_id).unwrap();
    assert_eq!(loaded_gpu, good_gpu);
}

// ===========================================================================
// Test 2: Full vs Delta equivalence + Depth-10 restore WITHOUT parent manifests
//         + False-dirt filtering
// ===========================================================================

#[test]
fn full_vs_delta_equivalence_depth_10_parent_free_and_false_dirt() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let clock_rebase = ClockRebase::new();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let mm = MmManager::new(&table_set, Arc::clone(&pool), platform, MmConfig::default()).unwrap();
    let reg = quiescence.register();

    // Custom columnar table participating in the 10-step delta chain.
    let widget_table = table_set.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let widget_lock = widget_table
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let widget_col = widget_table
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), widget_lock.domain())
        .unwrap();

    // Create an AddressSpace with a 64-page (256 KiB) anonymous mapping + a 16-page FileContent.
    let as_h = mm.create_address_space(&reg).unwrap();
    let base_va = 0x1000_0000u64;
    let num_pages = 64u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        base_va,
        num_pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    let fc_h = mm.create_file_content(&reg).unwrap();
    let fc_pages = 16u64;

    // Seed initial pages & table rows.
    let mut expected_as_pages: Vec<[u8; PAGE_SIZE]> = Vec::with_capacity(num_pages as usize);
    for p in 0..num_pages {
        let pat = page_pattern(0, p);
        mm.copy_out(as_h, base_va + p * PAGE_SIZE_U64, &pat)
            .unwrap();
        expected_as_pages.push(pat);
    }
    let mut expected_fc_pages: Vec<[u8; PAGE_SIZE]> = Vec::with_capacity(fc_pages as usize);
    for p in 0..fc_pages {
        let pat = page_pattern(99, p);
        mm.write_file(fc_h, p * PAGE_SIZE_U64, &pat).unwrap();
        expected_fc_pages.push(pat);
    }

    let mut widget_handles = Vec::new();
    for i in 0..8u64 {
        let mut draft = widget_table.alloc_draft(&reg).unwrap();
        widget_col.init(
            &mut draft,
            WidgetRowV1 {
                id: i,
                value: i * 100,
            },
        );
        widget_handles.push(draft.publish());
    }

    let mut lineage = SnapshotLineage::new();
    let initial_family = lineage.family_id;
    let mut delta_manifest_ids = Vec::new();
    let mut total_false_dirty = 0u64;

    // Capture step 0 (initial delta) + steps 1..=10 (10-step delta chain!).
    for step in 0..=10u64 {
        if step > 0 {
            // Mutate 4 pages of AddressSpace with NEW content.
            for k in 0..4u64 {
                let p = (step * 5 + k * 7) % num_pages;
                let pat = page_pattern(step, p);
                mm.copy_out(as_h, base_va + p * PAGE_SIZE_U64, &pat)
                    .unwrap();
                expected_as_pages[p as usize] = pat;
            }
            // Write 2 FALSE-DIRTY pages (exact same bytes written back -> triggers software dirty,
            // MUST be detected and skipped by Issue #100 false-dirt filtering!).
            for k in 0..2u64 {
                let p = (step * 3 + k * 11 + 1) % num_pages;
                let same = expected_as_pages[p as usize];
                mm.copy_out(as_h, base_va + p * PAGE_SIZE_U64, &same)
                    .unwrap();
            }
            // Mutate 2 pages of FileContent.
            for k in 0..2u64 {
                let p = (step * 2 + k) % fc_pages;
                let pat = page_pattern(1000 + step, p);
                mm.write_file(fc_h, p * PAGE_SIZE_U64, &pat).unwrap();
                expected_fc_pages[p as usize] = pat;
            }
            // Mutate 1 row in widget_table.
            let row_idx = (step as usize) % widget_handles.len();
            let mut wg = widget_lock
                .write(&widget_table, widget_handles[row_idx])
                .unwrap();
            wg.write(&widget_col).value = step * 1000 + (row_idx as u64);
        }

        let tbl_src = TableSource::new("widgets", &widget_table);
        let input = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &quiescence,
            clock_rebase: Some(&clock_rebase),
            mm: Some(&mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[(1, fc_h)],
            tables: &[&tbl_src],
            secrets_provider: None,
        };
        let committed = SnapshotEngine::capture_snapshot(
            &input,
            &store,
            CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
            &mut lineage,
            |_| {},
        )
        .unwrap();

        assert_eq!(committed.manifest.family_id, initial_family);
        if step == 0 {
            assert_eq!(committed.manifest.parent_manifest, None);
        } else {
            assert_eq!(
                committed.manifest.parent_manifest,
                Some(*delta_manifest_ids.last().unwrap())
            );
            total_false_dirty += committed.stats.false_dirty_pages;
        }
        delta_manifest_ids.push(committed.manifest_id);
    }

    assert!(
        total_false_dirty >= 10,
        "expected false-dirty pages to be detected & filtered across delta steps, got {total_false_dirty}"
    );

    // Capture a FULL snapshot of the exact same final state!
    let mut full_lineage = lineage.clone();
    let tbl_src = TableSource::new("widgets", &widget_table);
    let full_input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: Some(&clock_rebase),
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[(1, fc_h)],
        tables: &[&tbl_src],
        secrets_provider: None,
    };
    let full_committed = SnapshotEngine::capture_snapshot(
        &full_input,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut full_lineage,
        |_| {},
    )
    .unwrap();

    // Full snapshot MUST start a fresh family and hold ZERO parent_manifest reference!
    assert_ne!(full_committed.manifest.family_id, initial_family);
    assert_eq!(full_committed.manifest.parent_manifest, None);
    assert_eq!(full_committed.manifest.mode, SnapshotMode::Full);

    // DELETE ALL PARENT MANIFESTS (steps 0..10) from BlobStore BEFORE restoring step 10!
    // Proves Issue #100 depth-independent restore NEVER reads parent manifests!
    for parent_id in &delta_manifest_ids[..10] {
        assert!(store.delete(parent_id, None).unwrap());
    }
    let depth10_id = *delta_manifest_ids.last().unwrap();

    // Helper: restore a manifest into a completely fresh MmManager + Table and verify bit-for-bit!
    let verify_restore = |manifest_id: &BlobId| {
        let q2 = QuiescenceDomain::new();
        let ts2 = TableSet::new(Arc::clone(&q2));
        let pool2 = Arc::new(ExtentPool::new());
        let plat2 = MockPlatform::new();
        let mm2 = MmManager::new(&ts2, pool2, plat2, MmConfig::default()).unwrap();
        let reg2 = q2.register();
        let mut wt2 = ts2.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            1,
        );
        let wl2 = wt2.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
        let wc2 = wt2
            .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), wl2.domain())
            .unwrap();

        let schema_reg = SchemaRegistry::new();
        let clk2 = ClockRebase::new();
        let mut tgt = TableTarget::new("widgets", &mut wt2);
        let mut tables_slice: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] =
            [&mut tgt];
        let mut r_input = RestoreInput {
            schema_registry: &schema_reg,
            clock_rebase: &clk2,
            tasks: None,
            mm: Some(&mm2),
            thread: Some(&reg2),
            deferred: None,
            tables: &mut tables_slice,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let restored = SnapshotEngine::restore_snapshot(
            &store,
            manifest_id,
            RestoreOptions::resume(1),
            &mut r_input,
        )
        .unwrap();

        // Verify lazy restore faulted ZERO pages upfront!
        for b in &restored.backings {
            assert_eq!(b.stats().page_in_calls, 0);
        }

        // Verify bit-for-bit AddressSpace memory equivalence!
        let restored_as = restored.restored_spaces[0].1;
        let mut buf = vec![0u8; PAGE_SIZE];
        for (p, expected) in expected_as_pages.iter().enumerate() {
            mm2.copy_in(restored_as, base_va + (p as u64) * PAGE_SIZE_U64, &mut buf)
                .unwrap();
            assert_eq!(
                buf.as_slice(),
                expected.as_slice(),
                "AddressSpace page {p} mismatch for manifest {manifest_id:?}"
            );
        }

        // Verify bit-for-bit FileContent equivalence!
        let restored_fc = restored.restored_files[0].1;
        for (p, expected) in expected_fc_pages.iter().enumerate() {
            let n = mm2
                .read_file(restored_fc, (p as u64) * PAGE_SIZE_U64, &mut buf)
                .unwrap();
            assert_eq!(n, PAGE_SIZE);
            assert_eq!(
                buf.as_slice(),
                expected.as_slice(),
                "FileContent page {p} mismatch for manifest {manifest_id:?}"
            );
        }

        // Verify exact table rows equivalence (drop each LockLevel::ProcessTree guard before next).
        for (idx, &wh) in widget_handles.iter().enumerate() {
            let orig_val = *widget_lock
                .read(&widget_table, wh)
                .unwrap()
                .read(&widget_col);
            let rest_val = *wl2.read(&wt2, wh).unwrap().read(&wc2);
            assert_eq!(rest_val, orig_val, "table row {idx} mismatch");
        }

        let _ = mm2.destroy_address_space(&reg2, restored_as);
    };

    verify_restore(&depth10_id);
    verify_restore(&full_committed.manifest_id);
}

// ===========================================================================
// Test 3: Durable vs Transient Secrets + Envelope-Only Ref Discovery (GC Rule)
// ===========================================================================

struct DummySecretsProvider(Vec<u8>);

impl TransientSecretsProvider for DummySecretsProvider {
    fn capture_transient_secrets(&self) -> Result<Option<Vec<u8>>, SnapshotError> {
        Ok(Some(self.0.clone()))
    }
}

#[test]
fn durable_strips_and_forbids_secrets_and_envelopes_expose_full_blob_graph() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let mm = MmManager::new(&table_set, pool, platform, MmConfig::default()).unwrap();
    let reg = quiescence.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x2000_0000u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        8 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..8u64 {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(7, p))
            .unwrap();
    }

    let (fs_blob, _) = store.put_data(b"root-fs-image").unwrap();
    let (gpu_blob, _) = store.put_data(b"gpu-ctx-bytes").unwrap();
    let secrets_provider = DummySecretsProvider(b"tls-1.3-session-secret-key".to_vec());

    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[(1, as_h)],
        file_contents: &[],
        tables: &[],
        secrets_provider: Some(&secrets_provider),
    };

    // 1. Durable snapshot MUST strip transient secrets even when provider is supplied.
    let mut lineage = SnapshotLineage::new();
    let mut durable_opts = CaptureOptions::durable_full(JobId::new(1, 5), HostArch::Arm64);
    durable_opts.parts = SnapshotParts::ALL;
    durable_opts.fs_roots = vec![FsRootRef {
        mount_path: "/".into(),
        fs_kind: "extentfs".into(),
        root_blob: fs_blob,
        lease_epoch: 0,
    }];
    durable_opts.gpu_meta = Some(GpuSnapshotMeta {
        card_model: "B200".into(),
        driver_version: "570.0".into(),
        slice_profile: "full".into(),
        config_flags: 1,
        driver_state_blob: gpu_blob,
        gpu_memory_tree_root: None,
    });
    let durable_snap =
        SnapshotEngine::capture_snapshot(&input, &store, durable_opts, &mut lineage, |_| {})
            .unwrap();
    assert!(durable_snap.manifest.durable);
    assert_eq!(durable_snap.manifest.transient_secrets, None);

    // Explicitly forcing transient_secrets onto a durable manifest MUST fail validation & encode!
    let mut illegal = durable_snap.manifest.clone();
    illegal.transient_secrets = Some(b"forbidden".to_vec());
    assert!(matches!(
        illegal.validate(),
        Err(SnapshotError::TransientSecretsForbiddenInDurable)
    ));
    assert!(matches!(
        illegal.to_envelope(),
        Err(SnapshotError::TransientSecretsForbiddenInDurable)
    ));

    // 2. Transient manifest (`durable == false`) carries TLS secrets cleanly.
    let mut transient_opts = CaptureOptions::durable_delta(JobId::new(1, 5), HostArch::Arm64);
    transient_opts.durable = false;
    let transient_snap =
        SnapshotEngine::capture_snapshot(&input, &store, transient_opts, &mut lineage, |_| {})
            .unwrap();
    assert!(!transient_snap.manifest.durable);
    assert_eq!(
        transient_snap.manifest.transient_secrets.as_deref(),
        Some(b"tls-1.3-session-secret-key".as_slice())
    );

    // 3. Envelope-only graph traversal from `durable_snap.manifest_id` using ONLY
    //    `IndexEnvelope::parse_refs` MUST discover 100% of referenced blobs!
    let mut discovered: HashSet<BlobId> = HashSet::new();
    let mut queue: VecDeque<BlobId> = VecDeque::new();
    queue.push_back(durable_snap.manifest_id);
    discovered.insert(durable_snap.manifest_id);

    while let Some(id) = queue.pop_front() {
        if id.tag.class() == rvisor_blob::BlobClass::Index {
            let bytes = store.get(&id).unwrap();
            let (_kind, refs) = IndexEnvelope::parse_refs(&bytes).unwrap();
            for r in refs {
                if discovered.insert(r) {
                    queue.push_back(r);
                }
            }
        }
    }

    assert!(discovered.contains(&fs_blob));
    assert!(discovered.contains(&gpu_blob));
    let tree_root = durable_snap.manifest.memory_tree_root.unwrap();
    assert!(discovered.contains(&tree_root));
    // Verify EVERY data blob referenced by the extent tree was discovered from envelopes alone!
    let reader = rvisor_warden_snapshot::ExtentTreeReader::new(Arc::clone(&store), tree_root);
    for entry in reader.collect_all().unwrap() {
        if let rvisor_warden_snapshot::ExtentBacking::Blob { blob_id, .. } = entry.backing {
            assert!(
                discovered.contains(&blob_id),
                "data blob {blob_id:?} was not reachable from IndexEnvelope::parse_refs!"
            );
        }
    }
}

// ===========================================================================
// Test 4: STW + Concurrent Guest Mutation + Background Commit + Zero Leaks
//         + Short-Wait STW Timeout Rollback
// ===========================================================================

#[test]
fn stw_background_commit_concurrency_isolation_and_zero_extent_leaks() {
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
    let va = 0x3000_0000u64;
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

    let frozen_expected: Vec<[u8; PAGE_SIZE]> =
        (0..num_pages).map(|p| page_pattern(11, p)).collect();
    for (p, pat) in frozen_expected.iter().enumerate() {
        mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, pat)
            .unwrap();
    }

    let frames_before = pool.live_frames();
    let lineage = SnapshotLineage::new();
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

    // Phase 1: STW capture — world MUST ALREADY be resumed upon return!
    let frozen = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(JobId::new(1, 20), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();
    assert!(
        !stw.is_world_stopped(),
        "world MUST resume immediately before background hashing/commit"
    );
    assert_eq!(frozen.held_page_count(), num_pages as usize);

    // Spawn background commit while parent IMMEDIATELY overwrites EVERY SINGLE PAGE!
    let bg_handle = frozen.commit_in_background(Arc::clone(&store));

    // Mutate every page concurrently with background commit!
    let mutated_expected: Vec<[u8; PAGE_SIZE]> =
        (0..num_pages).map(|p| page_pattern(77, p)).collect();
    for (p, pat) in mutated_expected.iter().enumerate() {
        mm.copy_out(as_h, va + (p as u64) * PAGE_SIZE_U64, pat)
            .unwrap();
    }

    let committed = bg_handle.join().unwrap();

    // Parent MUST see its new mutated bytes!
    let mut buf = vec![0u8; PAGE_SIZE];
    for (p, expected) in mutated_expected.iter().enumerate() {
        mm.copy_in(as_h, va + (p as u64) * PAGE_SIZE_U64, &mut buf)
            .unwrap();
        assert_eq!(buf.as_slice(), expected.as_slice());
    }

    // Committed snapshot MUST contain exact pre-mutation frozen bytes!
    let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        committed.manifest.memory_tree_root.unwrap(),
    );
    for (p, expected) in frozen_expected.iter().enumerate() {
        let got = reader
            .read_page_bytes(
                address_space_object_id(1),
                (va / PAGE_SIZE_U64) + (p as u64),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            got.as_slice(),
            expected.as_slice(),
            "background commit observed torn/mutated guest memory on page {p}!"
        );
    }

    // ZERO leaked extent refcounts after background commit finishes!
    assert_eq!(
        pool.live_frames(),
        frames_before,
        "frozen extent holds must be completely released after commit"
    );

    // Also verify: parent destroys AddressSpace BEFORE commit completes (A:F9.2),
    // yet frozen holds keep extents alive until commit finishes, then live_frames drops cleanly!
    let frozen2 = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_full(JobId::new(1, 20), HostArch::Arm64),
        &committed.lineage,
        |_| {},
    )
    .unwrap();
    mm.destroy_address_space(&reg, as_h).unwrap();
    // Frozen extents are STILL alive because `frozen2` holds them!
    assert!(pool.live_frames() >= num_pages as usize);
    let committed2 = frozen2.commit_to_store(&store).unwrap();
    // Now ONLY the shared trampoline page (1 frame) remains in ExtentPool!
    assert_eq!(
        pool.live_frames(),
        1,
        "all frozen frames must be reclaimed once parent and commit guard both drop"
    );

    // Verify committed2 still captured every mutated page intact!
    let reader2 = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        committed2.manifest.memory_tree_root.unwrap(),
    );
    for (p, expected) in mutated_expected.iter().enumerate() {
        let got = reader2
            .read_page_bytes(
                address_space_object_id(1),
                (va / PAGE_SIZE_U64) + (p as u64),
            )
            .unwrap()
            .unwrap();
        assert_eq!(got.as_slice(), expected.as_slice());
    }
}

#[test]
fn stw_short_wait_timeout_aborts_cleanly_without_harming_sandbox() {
    let _h = test_host();
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let stw = StopTheWorldCoordinator::new();

    let reg_main = quiescence.register();
    let spawned = tasks
        .spawn_init_process(&reg_main, TaskHandleSet::default())
        .unwrap();
    let task_h = spawned.task;

    let stop_worker = Arc::new(AtomicBool::new(false));
    let short_done = Arc::new(AtomicBool::new(false));
    let t_tasks = Arc::clone(&tasks);
    let t_q = Arc::clone(&quiescence);
    let t_stop = Arc::clone(&stop_worker);
    let t_done = Arc::clone(&short_done);

    let worker = thread::spawn(move || {
        let mut reg = t_q.register();
        let mut owner = spawned.owner;
        let ticket = t_tasks.prepare_wait(task_h);
        let res = t_tasks.wait_with_ticket(&owner, &mut reg, ticket, WaitKind::Short, None);
        assert_eq!(
            res,
            WaitResult::Woken,
            "WaitKind::Short must NOT be aborted by STW timeout"
        );
        t_done.store(true, Ordering::Release);

        while !t_stop.load(Ordering::Acquire) {
            let (o, _) = t_tasks.park_if_stop_requested(owner, &mut reg);
            owner = o;
            thread::sleep(Duration::from_millis(1));
        }
        let _ = t_tasks.exit_task(owner, 0, &reg);
    });

    while !tasks.waiters().is_in_short_wait(task_h) {
        thread::yield_now();
    }

    let input: CaptureInput<'_, MockPlatform> = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &quiescence,
        clock_rebase: None,
        mm: None,
        address_spaces: &[],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let mut opts =
        CaptureOptions::filesystem_only(JobId::new(1, 99), HostArch::Arm64, SnapshotMode::Delta);
    opts.stw_timeout = Duration::from_millis(30);

    let lineage = SnapshotLineage::new();
    let err = SnapshotEngine::prepare_snapshot_stw(&input, opts.clone(), &lineage, |_| {});
    assert!(matches!(err, Err(SnapshotError::StopTimedOut)));
    assert!(!short_done.load(Ordering::Acquire));
    assert!(!stw.is_world_stopped());

    // Complete the Short wait -> subsequent snapshot MUST succeed!
    assert!(tasks.wake_task(task_h));
    while !short_done.load(Ordering::Acquire) {
        thread::yield_now();
    }

    opts.stw_timeout = Duration::from_secs(2);
    let ok = SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {});
    assert!(ok.is_ok());

    stop_worker.store(true, Ordering::Release);
    worker.join().unwrap();
}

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
    assert_eq!(total_warm_hits, hot_pages.len() as u64);
    assert_eq!(
        total_ondemand_reads, 0,
        "warm-preloaded pages must incur 0 on-demand BlobStore reads"
    );
    let _ = mm3.destroy_address_space(&reg3, ras3);
}

// ===========================================================================
// Test 6: S5a Resume & S5b Clone Hooks, Clock Rebase, RNG Reseed, Waiter Wake
// ===========================================================================

struct RecordingRebuilder {
    name: &'static str,
    calls: Mutex<Vec<(JobId, u64)>>,
}

impl HostResourceRebuilder for RecordingRebuilder {
    fn name(&self) -> &str {
        self.name
    }

    fn rebuild(&self, ctx: &RebuildContext<'_>) -> Result<(), SnapshotError> {
        self.calls
            .lock()
            .unwrap()
            .push((ctx.effective_job_id, ctx.sandbox_epoch));
        Ok(())
    }
}

struct RecordingIdentityHook {
    rewritten: Mutex<Vec<(JobId, Option<String>)>>,
}

impl IdentityRewriteHook for RecordingIdentityHook {
    fn name(&self) -> &str {
        "identity-rewrite"
    }

    fn rewrite_identity(
        &self,
        new_job_id: JobId,
        new_network_identity: Option<&str>,
    ) -> Result<(), SnapshotError> {
        self.rewritten
            .lock()
            .unwrap()
            .push((new_job_id, new_network_identity.map(str::to_owned)));
        Ok(())
    }
}

struct RecordingCloneHook {
    name: &'static str,
    resets: Mutex<Vec<(JobId, u64, [u8; 32])>>,
}

impl CloneResetHook for RecordingCloneHook {
    fn name(&self) -> &str {
        self.name
    }

    fn on_clone_reset(&self, ctx: &CloneContext<'_>) -> Result<(), SnapshotError> {
        self.resets.lock().unwrap().push((
            ctx.new_job_id,
            ctx.sandbox_epoch,
            ctx.reseeded_rng_seed,
        ));
        Ok(())
    }
}

#[test]
fn s5a_resume_and_s5b_clone_semantics() {
    // Isolate custom clock jumps on a dedicated scoped host so parallel tests
    // never observe monotonic clock shifts.
    static CLOCK_HOST: OnceLock<SnapshotTestHost> = OnceLock::new();
    let h = CLOCK_HOST.get_or_init(SnapshotTestHost::new);
    rvisor_kernel_core::with_scoped_host(h, || {
        let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

        // Set high source host monotonic clock (simulating long-running source machine).
        h.set_clocks(50_000_000_000_000, 1_760_000_000_000_000_000);

        let quiescence = QuiescenceDomain::new();
        let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
        let stw = StopTheWorldCoordinator::new();
        let src_clock = ClockRebase::new();
        let mut lineage = SnapshotLineage::new();

        let cap_in: CaptureInput<'_, MockPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &quiescence,
            clock_rebase: Some(&src_clock),
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let orig_job_id = JobId::new(3, 42);
        let snap = SnapshotEngine::capture_snapshot(
            &cap_in,
            &store,
            CaptureOptions::filesystem_only(orig_job_id, HostArch::Arm64, SnapshotMode::Full),
            &mut lineage,
            |_| {},
        )
        .unwrap();

        // Simulate restoring onto a freshly booted target host with MUCH SMALLER monotonic clock
        // and LATER wall clock!
        h.set_clocks(10_000_000, 1_760_003_600_000_000_000);

        let rebuilder_files = RecordingRebuilder {
            name: "files-rebuilder",
            calls: Mutex::new(Vec::new()),
        };
        let rebuilder_timers = RecordingRebuilder {
            name: "timers-rebuilder",
            calls: Mutex::new(Vec::new()),
        };
        let id_hook = RecordingIdentityHook {
            rewritten: Mutex::new(Vec::new()),
        };
        let socket_reset_hook = RecordingCloneHook {
            name: "eager-socket-reset",
            resets: Mutex::new(Vec::new()),
        };
        let epoll_epoch_hook = RecordingCloneHook {
            name: "epoll-epoch-bump",
            resets: Mutex::new(Vec::new()),
        };

        // --- Part A: S5a Resume ---
        let sr = SchemaRegistry::new();
        let resume_clk = ClockRebase::new();
        let resumed = {
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut resume_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &resume_clk,
                tasks: None,
                mm: None,
                thread: None,
                deferred: None,
                tables: &mut empty_tables,
                resource_rebuilders: &[&rebuilder_files, &rebuilder_timers],
                identity_hook: Some(&id_hook),
                clone_hooks: &[&socket_reset_hook, &epoll_epoch_hook],
            };
            SnapshotEngine::restore_snapshot(
                &store,
                &snap.manifest_id,
                RestoreOptions::resume(1),
                &mut resume_in,
            )
            .unwrap()
        };

        // Monotonic clock MUST NOT jump backwards!
        assert!(
            resume_clk.now_nanos(ClockId::Monotonic) >= snap.manifest.saved_clocks.monotonic_ns,
            "monotonic clock jumped backwards across resume!"
        );
        // Wall clock MUST jump to current target host realtime!
        assert_eq!(resumed.clock_offsets.realtime_offset_ns, 0);
        assert!(resume_clk.now_nanos(ClockId::Realtime) >= 1_760_003_600_000_000_000);

        // Resume keeps JobId & sandbox_epoch, runs rebuilders, and NEVER runs clone hooks/RNG reseed!
        assert_eq!(resumed.effective_job_id, orig_job_id);
        assert_eq!(resumed.sandbox_epoch, snap.manifest.sandbox_epoch);
        assert_eq!(resumed.reseeded_rng_seed, None);
        assert_eq!(
            resumed.rebuild_hooks_invoked,
            vec!["files-rebuilder", "timers-rebuilder"]
        );
        assert!(resumed.clone_hooks_invoked.is_empty());
        assert!(id_hook.rewritten.lock().unwrap().is_empty());
        assert!(socket_reset_hook.resets.lock().unwrap().is_empty());

        // --- Part B: S5b Clone (with active WaitQueue + Epoll waiter!) ---
        let q_clone = QuiescenceDomain::new();
        let tasks_clone = TaskTables::new(Arc::clone(&q_clone)).unwrap();
        let reg_clone = q_clone.register();
        let wq = tasks_clone.wait_table().create_queue(&reg_clone).unwrap();
        let _epoll_entry = tasks_clone
            .wait_table()
            .attach(
                wq,
                WakeKind::Epoll {
                    target: 77,
                    key: 99,
                },
                0x1, // POLLIN only — clone reset MUST still notify regardless of interest_mask!
                0,
                &reg_clone,
            )
            .unwrap();
        let mut deferred = DeferredList::new();
        let clone_clk = ClockRebase::new();
        let clone_job_id = JobId::new(9, 777);

        let cloned = {
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut clone_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &clone_clk,
                tasks: Some(&tasks_clone),
                mm: None,
                thread: Some(&reg_clone),
                deferred: Some(&mut deferred),
                tables: &mut empty_tables,
                resource_rebuilders: &[&rebuilder_files, &rebuilder_timers],
                identity_hook: Some(&id_hook),
                clone_hooks: &[&socket_reset_hook, &epoll_epoch_hook],
            };
            SnapshotEngine::restore_snapshot(
                &store,
                &snap.manifest_id,
                RestoreOptions::clone_sandbox(1, clone_job_id, Some("fd00::777".into())),
                &mut clone_in,
            )
            .unwrap()
        };

        assert_eq!(cloned.effective_job_id, clone_job_id);
        assert!(cloned.sandbox_epoch > snap.manifest.sandbox_epoch);
        assert_eq!(
            tasks_clone.wait_table().queue_sandbox_epoch(wq),
            Some(cloned.sandbox_epoch)
        );
        assert_eq!(cloned.clone_waiter_deferred_wakes, 1);
        assert!(clone_clk.now_nanos(ClockId::Monotonic) >= snap.manifest.saved_clocks.monotonic_ns);
        let seed1 = cloned.reseeded_rng_seed.expect("Clone must reseed RNG");
        assert_ne!(seed1, [0u8; 32]);
        assert_eq!(
            cloned.clone_hooks_invoked,
            vec!["identity-rewrite", "eager-socket-reset", "epoll-epoch-bump"]
        );
        assert_eq!(
            *id_hook.rewritten.lock().unwrap(),
            vec![(clone_job_id, Some("fd00::777".into()))]
        );
        assert_eq!(socket_reset_hook.resets.lock().unwrap().len(), 1);
        assert_eq!(epoll_epoch_hook.resets.lock().unwrap().len(), 1);

        // Drain deferred epoll wake and verify it carries the bumped sandbox_epoch!
        let mut saw_epoll_epoch = None;
        tasks_clone.drain_deferred_list(&mut deferred, &reg_clone, |act| {
            if let rvisor_kernel_task::DeferredAction::EpollWake {
                target,
                sandbox_epoch,
                ..
            } = act
            {
                assert_eq!(target, 77);
                saw_epoll_epoch = Some(sandbox_epoch);
            }
        });
        assert_eq!(saw_epoll_epoch, Some(cloned.sandbox_epoch));

        // Second clone MUST get a distinct RNG seed!
        let cloned2 = {
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut clone2_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &ClockRebase::new(),
                tasks: None,
                mm: None,
                thread: None,
                deferred: None,
                tables: &mut empty_tables,
                resource_rebuilders: &[],
                identity_hook: None,
                clone_hooks: &[],
            };
            SnapshotEngine::restore_snapshot(
                &store,
                &snap.manifest_id,
                RestoreOptions::clone_sandbox(1, JobId::new(9, 778), None),
                &mut clone2_in,
            )
            .unwrap()
        };
        assert_ne!(cloned2.reseeded_rng_seed.unwrap(), seed1);
    });
}

// ===========================================================================
// Test 7: S1 Schema Upgrade Registry — Committed Previous-Build v1 Fixture
//         -> v2 Upgrade, Multi-Hop v1 -> v2 -> v3 Chain, and min_build Rejection
// ===========================================================================

/// Committed previous-build v1 binary snapshot fixtures (captured from a v1
/// `Table<Task>` with `schema_version = 1`, `chunk_shift = 4`, single persisted
/// column `"widget": WidgetRowV1 { id, value }`, 3 live rows: (10, 100), (20, 200), (30, 300)).
const PREV_BUILD_V1_TABLE_BASE: &[u8] = include_bytes!("fixtures/prev_build_v1/table_base.bin");
const PREV_BUILD_V1_TABLE_INDEX: &[u8] = include_bytes!("fixtures/prev_build_v1/table_index.rvix");
const PREV_BUILD_V1_MANIFEST: &[u8] = include_bytes!("fixtures/prev_build_v1/manifest.rvix");

struct WidgetV1ToV2Upgrade;

impl MultiHopSchemaStep for WidgetV1ToV2Upgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            if let Some(src_idx) = source.column_index_by_name(&col.name) {
                plans.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: src_idx,
                });
            } else if col.name == "extra_v2" {
                plans.push(ColumnUpgradePlan::TransformRow);
            } else {
                plans.push(ColumnUpgradePlan::ZeroDefault);
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        if target_col.name == "extra_v2" {
            let src = source_row
                .column_bytes_by_name("widget")
                .ok_or(PersistError::CorruptImage("missing widget column"))?;
            let value = u64::from_le_bytes(src[8..16].try_into().expect("8 bytes"));
            let scaled = value * 3 + 7;
            dst[0..8].copy_from_slice(&scaled.to_le_bytes());
        }
        Ok(())
    }
}

struct WidgetV2ToV3Upgrade;

impl MultiHopSchemaStep for WidgetV2ToV3Upgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            if let Some(src_idx) = source.column_index_by_name(&col.name) {
                plans.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: src_idx,
                });
            } else if col.name == "extra_v3" {
                plans.push(ColumnUpgradePlan::TransformRow);
            } else {
                plans.push(ColumnUpgradePlan::ZeroDefault);
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        if target_col.name == "extra_v3" {
            let v2_bytes = source_row
                .column_bytes_by_name("extra_v2")
                .ok_or(PersistError::CorruptImage("missing extra_v2 column"))?;
            let scaled = u64::from_le_bytes(v2_bytes[0..8].try_into().expect("8 bytes"));
            let tag = scaled + 10_000;
            dst[0..8].copy_from_slice(&tag.to_le_bytes());
        }
        Ok(())
    }
}

#[test]
fn s1_previous_build_v1_fixture_upgrades_to_v2_and_v3_and_enforces_min_build() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    // Load the committed previous-build v1 binary artifacts into a fresh BlobStore.
    let (_base_id, _) = store.put_data(PREV_BUILD_V1_TABLE_BASE).unwrap();
    let idx_env = IndexEnvelope::decode(PREV_BUILD_V1_TABLE_INDEX).unwrap();
    let (_idx_id, _) = store.put_index(&idx_env).unwrap();
    let man_env = IndexEnvelope::decode(PREV_BUILD_V1_MANIFEST).unwrap();
    let (v1_manifest_id, _) = store.put_index(&man_env).unwrap();

    let loaded_v1 = SnapshotManifest::load(store.as_ref(), &v1_manifest_id).unwrap();
    assert_eq!(loaded_v1.schema_epoch, 1);
    assert_eq!(loaded_v1.min_build, 2);

    // 1. min_build enforcement: running build 1 MUST reject manifest requiring min_build 2!
    let empty_reg = SchemaRegistry::new();
    let mut no_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut reject_in: RestoreInput<'_, MockPlatform> = RestoreInput {
        schema_registry: &empty_reg,
        clock_rebase: &ClockRebase::new(),
        tasks: None,
        mm: None,
        thread: None,
        deferred: None,
        tables: &mut no_tables,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    assert!(matches!(
        SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(1),
            &mut reject_in
        ),
        Err(SnapshotError::IncompatibleBuild {
            required: 2,
            current: 1
        })
    ));

    // 2. Single-hop v1 -> v2 upgrade of the committed previous-build binary fixture!
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let mut table_v2 = ts2.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        2,
    );
    let lock_v2 = table_v2
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v2 = table_v2
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v2.domain())
        .unwrap();
    let col_extra_v2 = table_v2
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v2.domain())
        .unwrap();
    let v2_schema = table_v2.schema_descriptor();

    // Missing upgrade path MUST return SchemaUpgradeMissing!
    {
        let mut tgt = TableTarget::new("widgets", &mut table_v2);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut missing_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &empty_reg,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        assert!(matches!(
            SnapshotEngine::restore_snapshot(
                &store,
                &v1_manifest_id,
                RestoreOptions::resume(2),
                &mut missing_in
            ),
            Err(SnapshotError::SchemaUpgradeMissing {
                from_epoch: 1,
                to_epoch: 2,
                ..
            })
        ));
    }

    let mut reg = SchemaRegistry::new();
    reg.register_multi_hop_step(
        "widgets",
        1,
        2,
        Some(v2_schema.clone()),
        Box::new(WidgetV1ToV2Upgrade),
    );
    reg.register_multi_hop_step("widgets", 2, 3, None, Box::new(WidgetV2ToV3Upgrade));

    {
        let mut tgt = TableTarget::new("widgets", &mut table_v2);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut v2_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &reg,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _ = SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(2),
            &mut v2_in,
        )
        .unwrap();
    }

    let mut v2_rows = Vec::new();
    table_v2.for_each_live(|h| {
        let g = lock_v2.read(&table_v2, h).unwrap();
        v2_rows.push((*g.read(&col_widget_v2), *g.read(&col_extra_v2)));
    });
    v2_rows.sort_by_key(|(w, _)| w.id);
    assert_eq!(
        v2_rows,
        vec![
            (
                WidgetRowV1 { id: 10, value: 100 },
                WidgetExtraV2 { scaled: 307 }
            ),
            (
                WidgetRowV1 { id: 20, value: 200 },
                WidgetExtraV2 { scaled: 607 }
            ),
            (
                WidgetRowV1 { id: 30, value: 300 },
                WidgetExtraV2 { scaled: 907 }
            ),
        ]
    );

    // 3. Multi-hop v1 -> v2 -> v3 upgrade directly from the committed v1 fixture!
    let q3 = QuiescenceDomain::new();
    let ts3 = TableSet::new(Arc::clone(&q3));
    let mut table_v3 = ts3.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        3,
    );
    let lock_v3 = table_v3
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v3 = table_v3
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v3.domain())
        .unwrap();
    let col_extra_v2_in_v3 = table_v3
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v3.domain())
        .unwrap();
    let col_extra_v3 = table_v3
        .add_named_guarded_column::<WidgetExtraV3>(ColumnSpec::new("extra_v3"), lock_v3.domain())
        .unwrap();
    let col_zero_added = table_v3
        .add_named_guarded_column::<WidgetExtraV3>(ColumnSpec::new("zero_added"), lock_v3.domain())
        .unwrap();

    // Update final hop target_schema for v2 -> v3 so multi-hop transforms all target columns cleanly.
    reg.register_multi_hop_step(
        "widgets",
        2,
        3,
        Some(table_v3.schema_descriptor()),
        Box::new(WidgetV2ToV3Upgrade),
    );

    {
        let mut tgt = TableTarget::new("widgets", &mut table_v3);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut v3_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &reg,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _ = SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(3),
            &mut v3_in,
        )
        .unwrap();
    }

    let mut v3_rows = Vec::new();
    table_v3.for_each_live(|h| {
        let g = lock_v3.read(&table_v3, h).unwrap();
        v3_rows.push((
            *g.read(&col_widget_v3),
            *g.read(&col_extra_v2_in_v3),
            *g.read(&col_extra_v3),
            *g.read(&col_zero_added),
        ));
    });
    v3_rows.sort_by_key(|(w, _, _, _)| w.id);
    assert_eq!(
        v3_rows,
        vec![
            (
                WidgetRowV1 { id: 10, value: 100 },
                WidgetExtraV2 { scaled: 307 },
                WidgetExtraV3 { tag: 10_307 },
                WidgetExtraV3 { tag: 0 },
            ),
            (
                WidgetRowV1 { id: 20, value: 200 },
                WidgetExtraV2 { scaled: 607 },
                WidgetExtraV3 { tag: 10_607 },
                WidgetExtraV3 { tag: 0 },
            ),
            (
                WidgetRowV1 { id: 30, value: 300 },
                WidgetExtraV2 { scaled: 907 },
                WidgetExtraV3 { tag: 10_907 },
                WidgetExtraV3 { tag: 0 },
            ),
        ]
    );

    // 4. Direct S2 AdditiveZeroUpgrade registered via `SchemaRegistry::register`.
    let q4 = QuiescenceDomain::new();
    let ts4 = TableSet::new(Arc::clone(&q4));
    let mut table_add = ts4.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        2,
    );
    let lock_add = table_add
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_w_add = table_add
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_add.domain())
        .unwrap();
    let col_z_add = table_add
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("zero_col"), lock_add.domain())
        .unwrap();
    let mut reg_add = SchemaRegistry::new();
    reg_add.register("widgets", 1, Box::new(AdditiveZeroUpgrade::new()));
    {
        let mut tgt = TableTarget::new("widgets", &mut table_add);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut add_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &reg_add,
            clock_rebase: &ClockRebase::new(),
            tasks: None,
            mm: None,
            thread: None,
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let _ = SnapshotEngine::restore_snapshot(
            &store,
            &v1_manifest_id,
            RestoreOptions::resume(2),
            &mut add_in,
        )
        .unwrap();
    }
    let mut count_add = 0usize;
    table_add.for_each_live(|h| {
        let g = lock_add.read(&table_add, h).unwrap();
        assert_eq!(g.read(&col_z_add).scaled, 0);
        assert!(g.read(&col_w_add).id >= 10);
        count_add += 1;
    });
    assert_eq!(count_add, 3);
}

// ===========================================================================
// Test 8: S9 Pass Scheduler & Exposure Accounting + LocalDirStore round-trip
// ===========================================================================

#[test]
fn s9_pass_scheduler_triggers_and_spot_exposure_accounting() {
    let _h = test_host();
    let tmp = TempDirGuard::new("s9-passes");
    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.path).unwrap());

    let quiescence = QuiescenceDomain::new();
    let table_set = TableSet::new(Arc::clone(&quiescence));
    let tasks = TaskTables::new(Arc::clone(&quiescence)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let pool = Arc::new(ExtentPool::new());
    let mm = MmManager::new(&table_set, pool, MockPlatform::new(), MmConfig::default()).unwrap();
    let reg = quiescence.register();

    let as_h = mm.create_address_space(&reg).unwrap();
    let va = 0x5000_0000u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        16 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..16u64 {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(1, p))
            .unwrap();
    }

    let policy = PassPolicy::spot_default(5_000, 32 * 1024)
        .with_spot_drain_budget(10_000, 12_000, 2_000) // budget = 100_000 B
        .with_full_compaction_every(2);
    let t0 = 1_000_000_000u64;
    let mut sched = PassScheduler::new(policy, t0);
    let mut lineage = SnapshotLineage::new();

    // Below thresholds -> no trigger.
    sched.record_dirty_pages(4); // 16 KiB < 32 KiB
    assert_eq!(sched.should_trigger(t0 + 1_000_000_000), PassTrigger::None);
    assert!(sched.tracker().is_within_budget());

    // 1. Cross dirty-byte threshold (32 KiB) -> DirtyBytesThreshold fires!
    sched.record_dirty_pages(4); // now 32 KiB
    assert_eq!(
        sched.should_trigger(t0 + 1_000_000_000),
        PassTrigger::DirtyBytesThreshold {
            dirty_bytes: 32 * 1024
        }
    );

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

    // Aborted pass (e.g. STW timeout) MUST keep dirty exposure intact!
    let abort_res = sched.maybe_run_pass(t0 + 1_000_000_000, |_| Err(SnapshotError::StopTimedOut));
    assert!(matches!(abort_res, Err(SnapshotError::StopTimedOut)));
    assert_eq!(sched.tracker().dirty_bytes_since_pass(), 32 * 1024);
    assert_eq!(sched.tracker().in_flight_uncommitted_bytes(), 0);

    // Execute pass 1 (Delta) -> resets dirty exposure and updates committed manifest!
    let m1 = sched
        .maybe_run_pass(t0 + 1_000_000_000, |mode| {
            let mut opts = CaptureOptions::durable_delta(JobId::new(2, 1), HostArch::Arm64);
            opts.mode = mode;
            SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {})
        })
        .unwrap()
        .expect("pass 1 must trigger");
    assert_eq!(m1.pass_seq, 1);
    assert_eq!(m1.mode, SnapshotMode::Delta);
    assert_eq!(sched.tracker().dirty_bytes_since_pass(), 0);
    assert_eq!(
        sched.tracker().last_committed_manifest(),
        Some(m1.manifest_id)
    );

    // 2. Timer threshold fires after 5_000 ms even with small dirty count!
    mm.copy_out(as_h, va, &page_pattern(2, 0)).unwrap();
    sched.record_dirty_pages(1);
    let t2 = m1.committed_at_ns + 5_500_000_000;
    assert!(matches!(
        sched.should_trigger(t2),
        PassTrigger::TimerElapsed { elapsed_ms: 5500 }
    ));
    let m2 = sched
        .maybe_run_pass(t2, |mode| {
            let mut opts = CaptureOptions::durable_delta(JobId::new(2, 1), HostArch::Arm64);
            opts.mode = mode;
            SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {})
        })
        .unwrap()
        .expect("pass 2 must trigger");
    assert_eq!(m2.pass_seq, 2);
    assert_eq!(m2.mode, SnapshotMode::Delta);

    // 3. Spot exposure budget exceeded via unpublished volume bytes -> triggers pass 3 (Full compaction!).
    sched.tracker_mut().set_unpublished_volume_bytes(110_000);
    let t3 = m2.committed_at_ns + 500_000_000;
    assert_eq!(
        sched.should_trigger(t3),
        PassTrigger::ExposureBudgetExceeded {
            exposure_bytes: 110_000,
            budget_bytes: 100_000,
        }
    );
    let m3 = sched
        .maybe_run_pass(t3, |mode| {
            let mut opts = CaptureOptions::durable_delta(JobId::new(2, 1), HostArch::Arm64);
            opts.mode = mode;
            SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {})
        })
        .unwrap()
        .expect("pass 3 must trigger");
    assert_eq!(m3.pass_seq, 3);
    assert_eq!(
        m3.mode,
        SnapshotMode::Full,
        "after 2 consecutive deltas, full_compaction_every=2 must run Full pass"
    );
    assert_eq!(sched.history().len(), 3);

    // 4. Spot + PreemptionOutcome::Terminate is exempt from exposure accounting!
    let mut term_policy = PassPolicy::spot_default(1_000, 4096);
    term_policy.preemption_outcome = PreemptionOutcome::Terminate;
    let mut term_tracker = ExposureTracker::new(term_policy, 0);
    term_tracker.record_dirty_bytes(10 * 1024 * 1024);
    assert_eq!(term_tracker.total_exposure_bytes(), 0);
    assert!(term_tracker.is_within_budget());
    assert_eq!(
        term_tracker.evaluate_trigger(100_000_000_000),
        PassTrigger::None
    );

    // Verify LocalDirStore actually persisted the latest manifest on disk and restores cleanly!
    let loaded = SnapshotManifest::load(store.as_ref(), &m3.manifest_id).unwrap();
    assert_eq!(loaded.mode, SnapshotMode::Full);
    assert_eq!(loaded.job_id, JobId::new(2, 1));
    let _ = mm.destroy_address_space(&reg, as_h);
}

// ===========================================================================
// Test 9: Snapshot-After-Lazy-Restore (Untouched Lazy Pages Preserved!)
// ===========================================================================

#[test]
fn snapshot_after_lazy_restore_preserves_untouched_pages_in_delta_and_full() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let q1 = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q1));
    let tasks1 = TaskTables::new(Arc::clone(&q1)).unwrap();
    let stw1 = StopTheWorldCoordinator::new();
    let mm1 = MmManager::new(
        &ts1,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg1 = q1.register();

    let as1 = mm1.create_address_space(&reg1).unwrap();
    let va = 0x6000_0000u64;
    let pages = 32u64;
    mm1.mmap_anonymous(
        &reg1,
        as1,
        va,
        pages * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..pages {
        mm1.copy_out(as1, va + p * PAGE_SIZE_U64, &page_pattern(5, p))
            .unwrap();
    }

    let mut lin1 = SnapshotLineage::new();
    let cap1 = CaptureInput {
        tasks: &tasks1,
        stw: &stw1,
        quiescence: &q1,
        clock_rebase: None,
        mm: Some(&mm1),
        address_spaces: &[(1, as1)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let s1 = SnapshotEngine::capture_snapshot(
        &cap1,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut lin1,
        |_| {},
    )
    .unwrap();

    // Restore lazily into mm2, mutate ONLY 2 pages (pages 3 and 17), NEVER touch the other 30!
    let q2 = QuiescenceDomain::new();
    let ts2 = TableSet::new(Arc::clone(&q2));
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let stw2 = StopTheWorldCoordinator::new();
    let mm2 = MmManager::new(
        &ts2,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg2 = q2.register();

    let sr = SchemaRegistry::new();
    let clk2 = ClockRebase::new();
    let mut restored = {
        let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
        let mut r_in = RestoreInput {
            schema_registry: &sr,
            clock_rebase: &clk2,
            tasks: None,
            mm: Some(&mm2),
            thread: Some(&reg2),
            deferred: None,
            tables: &mut empty_tables,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let mut opts = RestoreOptions::resume(1);
        opts.fetch_unit_pages = 1;
        SnapshotEngine::restore_snapshot(&store, &s1.manifest_id, opts, &mut r_in).unwrap()
    };

    let as2 = restored.restored_spaces[0].1;
    let mod3 = page_pattern(500, 3);
    let mod17 = page_pattern(500, 17);
    mm2.copy_out(as2, va + 3 * PAGE_SIZE_U64, &mod3).unwrap();
    mm2.copy_out(as2, va + 17 * PAGE_SIZE_U64, &mod17).unwrap();

    // Take Delta snapshot s2 AND Full snapshot s3 from lazily-restored mm2!
    let cap2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, as2)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let s2_delta = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    // Delta snapshot only wrote 2 dirty pages (8 KiB) while preserving all 30 untouched lazy pages!
    assert_eq!(s2_delta.stats.memory_data_bytes_written, 2 * PAGE_SIZE_U64);

    let s3_full = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 1), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    // Full snapshot materialized all 32 pages (2 resident + 30 streamed from prior tree).
    assert_eq!(
        s3_full.stats.memory_data_bytes_written,
        pages * PAGE_SIZE_U64
    );

    // Regression: taking ANOTHER Delta (s4) AFTER Full (s3) on the same lazily-restored
    // sandbox MUST keep all remaining untouched lazy pages intact (never silently deleting them).
    let mod21 = page_pattern(501, 21);
    mm2.copy_out(as2, va + 21 * PAGE_SIZE_U64, &mod21).unwrap();
    let s4_delta_after_full = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 1), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    assert_eq!(
        s4_delta_after_full.stats.memory_data_bytes_written,
        PAGE_SIZE_U64
    );

    // Verify s2_delta, s3_full, AND s4_delta_after_full contain exact expected bytes for ALL 32 pages!
    for (snap, has_mod21) in [
        (&s2_delta, false),
        (&s3_full, false),
        (&s4_delta_after_full, true),
    ] {
        let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
            Arc::clone(&store),
            snap.manifest.memory_tree_root.unwrap(),
        );
        for p in 0..pages {
            let got = reader
                .read_page_bytes(address_space_object_id(1), (va / PAGE_SIZE_U64) + p)
                .unwrap()
                .unwrap();
            let exp = match p {
                3 => mod3,
                17 => mod17,
                21 if has_mod21 => mod21,
                _ => page_pattern(5, p),
            };
            assert_eq!(got.as_slice(), exp.as_slice(), "mismatch on page {p}");
        }
    }

    let _ = mm1.destroy_address_space(&reg1, as1);
    let _ = mm2.destroy_address_space(&reg2, as2);
}

// ===========================================================================
// Test 10: munmap Propagation in Delta + Early Drop of FrozenSnapshot Leaks 0
// ===========================================================================

#[test]
fn munmap_removes_extents_and_aborted_frozen_snapshot_releases_all_holds() {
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
    let va = 0x7000_0000u64;
    mm.mmap_anonymous(
        &reg,
        as_h,
        va,
        16 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    for p in 0..16u64 {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(42, p))
            .unwrap();
    }

    let mut lineage = SnapshotLineage::new();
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

    // 1. Capture FrozenSnapshot and drop it WITHOUT committing -> zero leaked holds!
    let frames_before = pool.live_frames();
    {
        let frozen_aborted = SnapshotEngine::prepare_snapshot_stw(
            &input,
            CaptureOptions::durable_delta(JobId::new(1, 30), HostArch::Arm64),
            &lineage,
            |_| {},
        )
        .unwrap();
        assert_eq!(frozen_aborted.held_page_count(), 16);
        drop(frozen_aborted);
    }
    assert_eq!(pool.live_frames(), frames_before);

    // 2. Commit step 0 (all 16 pages), then munmap upper half [8..16), commit step 1 delta!
    let s0 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 30), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    assert!(s0.manifest.memory_tree_root.is_some());

    mm.munmap(&reg, as_h, va + 8 * PAGE_SIZE_U64, 8 * PAGE_SIZE_U64)
        .unwrap();
    let s1 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 30), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        s1.manifest.memory_tree_root.unwrap(),
    );
    let base_page = va / PAGE_SIZE_U64;
    for p in 0..8u64 {
        assert!(
            reader
                .lookup_page(address_space_object_id(1), base_page + p)
                .unwrap()
                .is_some(),
            "kept page {p} must remain in ExtentTree"
        );
    }
    for p in 8..16u64 {
        assert!(
            reader
                .lookup_page(address_space_object_id(1), base_page + p)
                .unwrap()
                .is_none(),
            "unmapped page {p} must be removed from ExtentTree"
        );
    }

    mm.destroy_address_space(&reg, as_h).unwrap();
    assert_eq!(pool.live_frames(), 1, "only trampoline frame should remain");
}

#[test]
fn restore_handles_high_and_max_sandbox_epoch_resume_sync_and_arch_mismatch() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let reg_schema = SchemaRegistry::new();
    let (fs_blob, _) = store.put_data(b"fs-root").unwrap();

    let put_manifest = |epoch: u64, arch: HostArch| -> BlobId {
        let m = SnapshotManifest {
            format_version: 1,
            schema_epoch: 1,
            min_build: 1,
            arch,
            job_id: JobId::new(1, 99),
            parts: SnapshotParts::FS_ONLY,
            mode: SnapshotMode::Full,
            durable: true,
            family_id: 7,
            parent_manifest: None,
            sandbox_epoch: epoch,
            saved_clocks: SavedClocks {
                monotonic_ns: 10,
                realtime_ns: 20,
                boottime_ns: 30,
            },
            table_entries: Vec::new(),
            memory_tree_root: None,
            memory_spaces: Vec::new(),
            file_contents: Vec::new(),
            fs_roots: vec![FsRootRef {
                mount_path: "/".into(),
                fs_kind: "extentfs".into(),
                root_blob: fs_blob,
                lease_epoch: 0,
            }],
            gpu_meta: None,
            transient_secrets: None,
            live_tasks: Vec::new(),
        };
        m.commit(store.as_ref()).unwrap().0
    };

    let q = QuiescenceDomain::new();
    let reg = q.register();
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let clk = ClockRebase::new();

    // 1. Resume syncs TaskTables::sandbox_epoch to a high manifest epoch in O(1).
    let high_epoch = 1u64 << 50;
    let m_high = put_manifest(high_epoch, HostArch::Arm64);
    let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in = RestoreInput::<MockPlatform> {
        schema_registry: &reg_schema,
        clock_rebase: &clk,
        tasks: Some(&tasks),
        mm: None,
        thread: Some(&reg),
        deferred: None,
        tables: &mut empty_tables,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let resumed =
        SnapshotEngine::restore_snapshot(&store, &m_high, RestoreOptions::resume(1), &mut r_in)
            .unwrap();
    assert_eq!(resumed.sandbox_epoch, high_epoch);
    assert_eq!(tasks.sandbox_epoch(), high_epoch);

    // 2. Clone advances O(1) strictly past `high_epoch`.
    let cloned = SnapshotEngine::restore_snapshot(
        &store,
        &m_high,
        RestoreOptions::clone_sandbox(1, JobId::new(1, 100), None),
        &mut r_in,
    )
    .unwrap();
    assert_eq!(cloned.sandbox_epoch, high_epoch + 1);
    assert_eq!(tasks.sandbox_epoch(), high_epoch + 1);

    // 3. Clone with `sandbox_epoch == u64::MAX` returns InvalidManifest immediately (no hang/panic).
    let m_max = put_manifest(u64::MAX, HostArch::Arm64);
    let max_err = match SnapshotEngine::restore_snapshot(
        &store,
        &m_max,
        RestoreOptions::clone_sandbox(1, JobId::new(1, 101), None),
        &mut r_in,
    ) {
        Err(err) => err,
        Ok(_) => panic!("clone with sandbox_epoch == u64::MAX must fail"),
    };
    assert!(matches!(max_err, SnapshotError::InvalidManifest(_)));

    // 4. Cross-arch restore (`X86_64` manifest into `Arm64` MockPlatform) fails with InvalidManifest.
    let pool = Arc::new(ExtentPool::new());
    let plat = MockPlatform::new();
    let ts = TableSet::new(Arc::clone(&q));
    let mm = MmManager::new(&ts, Arc::clone(&pool), plat, MmConfig::default()).unwrap();
    let m_x86 = put_manifest(2, HostArch::X86_64);
    let mut empty_tables_mm: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut r_in_mm = RestoreInput {
        schema_registry: &reg_schema,
        clock_rebase: &clk,
        tasks: Some(&tasks),
        mm: Some(&mm),
        thread: Some(&reg),
        deferred: None,
        tables: &mut empty_tables_mm,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let arch_err = match SnapshotEngine::restore_snapshot(
        &store,
        &m_x86,
        RestoreOptions::resume(1),
        &mut r_in_mm,
    ) {
        Err(err) => err,
        Ok(_) => panic!("cross-arch restore must fail"),
    };
    assert!(matches!(arch_err, SnapshotError::InvalidManifest(_)));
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

/// A clean zero `MAP_PRIVATE` file page is not frozen (`write_file` writes it in place), so
/// capture must not discard it: a `pwrite` racing the commit would be wiped from the live file.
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
        SnapshotEngine::capture_snapshot(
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
        mm.destroy_address_space(&reg, as_h).unwrap();
    }
}
