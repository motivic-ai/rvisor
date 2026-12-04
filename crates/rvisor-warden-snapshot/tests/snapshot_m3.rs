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
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_core::{
    CacheMode, DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, LockLevel, MapSource,
    Platform, PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{DeviceMapping, MmConfig, MmManager};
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
    MigrationRowView, MultiHopSchemaStep, PassPolicy, PassScheduler, PassTrigger, RVIM_FS_KIND,
    RebuildContext, RestoreInput, RestoreOptions, SavedClocks, SchemaRegistry, SnapshotEngine,
    SnapshotError, SnapshotLineage, SnapshotManifest, SnapshotMode, SnapshotParts, TableSource,
    TableTarget, TransientSecretsProvider, address_space_object_id,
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
    map_calls: AtomicU64,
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
            map_calls: AtomicU64::new(0),
            spaces: RwLock::new(HashMap::new()),
        })
    }

    fn map_calls(&self) -> u64 {
        self.map_calls.load(Ordering::Relaxed)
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
        self.map_calls.fetch_add(1, Ordering::Relaxed);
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

    // Neither FILESYSTEM nor MEMORY -> rejected; MEMORY alone is a memory snapshot
    // that carries no filesystem state.
    assert!(matches!(
        SnapshotParts(0).validate(),
        Err(SnapshotError::InvalidParts(_))
    ));
    assert!(matches!(
        SnapshotParts::GPU.validate(),
        Err(SnapshotError::InvalidParts(_))
    ));
    assert!(SnapshotParts::MEMORY.validate().is_ok());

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
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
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

    let mut image_root = fs_only_manifest.clone();
    image_root.fs_roots[0].fs_kind = RVIM_FS_KIND.into();
    for version in [1, 2] {
        image_root.format_version = version;
        let err = image_root.validate().unwrap_err();
        assert!(
            matches!(&err, SnapshotError::InvalidManifest(m) if m.contains("needs manifest version 3")),
            "version {version}: {err:?}"
        );
        assert!(image_root.commit(&store).is_err());
    }
    image_root.format_version = 3;
    let (image_id, _) = image_root.commit(&store).unwrap();
    assert_eq!(
        SnapshotManifest::load(&store, &image_id).unwrap(),
        image_root
    );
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
            guest_cpu: None,
            guestfs_state: None,
            volume_mounts: Vec::new(),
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

// ===========================================================================
// Test 12: Item #2 — Non-destructive STW dirty-state rollback when
//          FrozenSnapshot is dropped or BlobStore commit fails
// ===========================================================================

struct FailingBlobStore {
    inner: Arc<MemoryStore>,
    fail_puts: AtomicBool,
}

impl BlobStore for FailingBlobStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        if self.fail_puts.load(Ordering::Acquire) {
            return Err(rvisor_blob::BlobError::Io(std::io::Error::other(
                "injected put failure",
            )));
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

#[test]
fn aborted_or_failed_snapshot_rolls_back_dirty_state_without_losing_pages() {
    let _h = test_host();
    let backing_store = Arc::new(MemoryStore::new());
    let flakey = Arc::new(FailingBlobStore {
        inner: Arc::clone(&backing_store),
        fail_puts: AtomicBool::new(false),
    });
    let store: Arc<dyn BlobStore> = flakey.clone();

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

    let wt = ts.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let wl = wt.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
    let wc = wt
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), wl.domain())
        .unwrap();
    let mut d = wt.alloc_draft(&reg).unwrap();
    wc.init(&mut d, WidgetRowV1 { id: 1, value: 100 });
    let row_h = d.publish();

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
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(1, p))
            .unwrap();
    }

    let tbl_src = TableSource::new("widgets", &wt);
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

    // Baseline S1 committed. After S1 drops its FrozenExtentHold, page extents are refcount == 1,
    // so subsequent guest writes modify the SAME ExtentId in-place!
    let _s1 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    // Modify page 2 in-place + mutate table row, then take FrozenSnapshot and DROP it without committing!
    let mod_p2 = page_pattern(200, 2);
    mm.copy_out(as_h, va + 2 * PAGE_SIZE_U64, &mod_p2).unwrap();
    wl.write(&wt, row_h).unwrap().write(&wc).value = 222;
    let frames_before_drop = pool.live_frames();
    {
        let dropped_frozen = SnapshotEngine::prepare_snapshot_stw(
            &input,
            CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
            &lineage,
            |_| {},
        )
        .unwrap();
        drop(dropped_frozen);
    }
    assert_eq!(pool.live_frames(), frames_before_drop);

    // Next Delta S2 MUST STILL capture mod_p2 AND table row value == 222 (no lost dirty pages)!
    let s2 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    let r2 = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        s2.manifest.memory_tree_root.unwrap(),
    );
    assert_eq!(
        r2.read_page_bytes(address_space_object_id(1), (va / PAGE_SIZE_U64) + 2)
            .unwrap()
            .unwrap()
            .as_slice(),
        mod_p2.as_slice(),
        "dropped FrozenSnapshot must roll back dirty state so next delta captures page 2"
    );

    // Now modify page 5 in-place + mutate table row to 333, and fail commit in BlobStore!
    let mod_p5 = page_pattern(300, 5);
    mm.copy_out(as_h, va + 5 * PAGE_SIZE_U64, &mod_p5).unwrap();
    wl.write(&wt, row_h).unwrap().write(&wc).value = 333;
    flakey.fail_puts.store(true, Ordering::Release);
    let fail_res = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    );
    assert!(matches!(fail_res, Err(SnapshotError::Blob(_))));
    assert_eq!(pool.live_frames(), frames_before_drop);

    // Re-enable BlobStore and retry Delta S3 -> MUST capture mod_p5 AND table row value == 333!
    flakey.fail_puts.store(false, Ordering::Release);
    let s3 = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 50), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();
    let r3 = rvisor_warden_snapshot::ExtentTreeReader::new(
        Arc::clone(&store),
        s3.manifest.memory_tree_root.unwrap(),
    );
    assert_eq!(
        r3.read_page_bytes(address_space_object_id(1), (va / PAGE_SIZE_U64) + 5)
            .unwrap()
            .unwrap()
            .as_slice(),
        mod_p5.as_slice(),
        "failed BlobStore commit must roll back dirty state so retry captures page 5"
    );

    // Restore S3 table and verify row value == 333 survived BOTH the dropped and failed snapshots!
    let q_r = QuiescenceDomain::new();
    let ts_r = TableSet::new(Arc::clone(&q_r));
    let mut wt_r = ts_r.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let wl_r = wt_r.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
    let wc_r = wt_r
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), wl_r.domain())
        .unwrap();
    let sr = SchemaRegistry::new();
    let clk = ClockRebase::new();
    let mut tgt = TableTarget::new("widgets", &mut wt_r);
    let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
    let mut r_in: RestoreInput<'_, MockPlatform> = RestoreInput {
        schema_registry: &sr,
        clock_rebase: &clk,
        tasks: None,
        mm: None,
        thread: None,
        deferred: None,
        tables: &mut targets,
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    SnapshotEngine::restore_snapshot(
        &store,
        &s3.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in,
    )
    .unwrap();
    let restored_val = wl_r.read(&wt_r, row_h).unwrap().read(&wc_r).value;
    assert_eq!(restored_val, 333);

    mm.destroy_address_space(&reg, as_h).unwrap();
}

// ===========================================================================
// Test 13: Items #3 & #6 — Lazy restore WITHOUT `tree.collect_all()`, plus exact
//          lazy invalidation on `munmap`, `munmap + mmap_anonymous`, and `truncate_file`
// ===========================================================================

struct CountingBlobStore {
    inner: Arc<MemoryStore>,
    index_reads: AtomicU64,
}

impl BlobStore for CountingBlobStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        if id.tag.class() == rvisor_blob::BlobClass::Index {
            self.index_reads.fetch_add(1, Ordering::Relaxed);
        }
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

#[test]
fn lazy_restore_skips_full_tree_walk_and_invalidates_munmap_remap_and_truncate() {
    use rvisor_warden_snapshot::{ExtentTreeConfig, file_content_object_id};

    let _h = test_host();
    let counting = Arc::new(CountingBlobStore {
        inner: Arc::new(MemoryStore::new()),
        index_reads: AtomicU64::new(0),
    });
    let store: Arc<dyn BlobStore> = counting.clone();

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
    let va = 0x3000_0000u64;
    let pages = 64u64;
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
        mm1.copy_out(as1, va + p * PAGE_SIZE_U64, &page_pattern(77, p))
            .unwrap();
    }

    let fc1 = mm1.create_file_content(&reg1).unwrap();
    for p in 0..16u64 {
        mm1.write_file(fc1, p * PAGE_SIZE_U64, &page_pattern(88, p))
            .unwrap();
    }

    let mut lin1 = SnapshotLineage::new();
    let mut cap_opts = CaptureOptions::durable_full(JobId::new(1, 60), HostArch::Arm64);
    cap_opts.tree_config = ExtentTreeConfig {
        max_leaf_entries: 4,
        max_internal_children: 4,
    };
    cap_opts.blob_cap = 4 * PAGE_SIZE; // force many distinct leaf entries -> multi-level tree!
    let cap1 = CaptureInput {
        tasks: &tasks1,
        stw: &stw1,
        quiescence: &q1,
        clock_rebase: None,
        mm: Some(&mm1),
        address_spaces: &[(1, as1)],
        file_contents: &[(1, fc1)],
        tables: &[],
        secrets_provider: None,
    };
    let s1 = SnapshotEngine::capture_snapshot(&cap1, &store, cap_opts, &mut lin1, |_| {}).unwrap();
    mm1.destroy_address_space(&reg1, as1).unwrap();
    mm1.destroy_file_content(&reg1, fc1).unwrap();

    // Restore lazily WITHOUT preload_profile:
    // MUST read ONLY the 1 SnapshotManifest index blob and ZERO ExtentTreeNode blobs!
    counting.index_reads.store(0, Ordering::Release);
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
        let mut r_opts = RestoreOptions::resume(1);
        r_opts.fetch_unit_pages = 1;
        SnapshotEngine::restore_snapshot(&store, &s1.manifest_id, r_opts, &mut r_in).unwrap()
    };

    assert_eq!(
        counting.index_reads.load(Ordering::Acquire),
        1,
        "lazy restore without preload must read ONLY the manifest (0 ExtentTreeNode walks!)"
    );
    assert_eq!(
        restored.extent_tree.as_ref().unwrap().cached_node_count(),
        0,
        "restore_snapshot must NOT eagerly call tree.collect_all()"
    );
    assert!(
        restored.lineage.clean_pages.is_empty(),
        "restore_snapshot must NOT populate an eager per-page HashMap"
    );

    let as2 = restored.restored_spaces[0].1;
    let fc2 = restored.restored_files[0].1;

    // 1. Read-only fault page 2 (must match base via on-demand false-dirt check: 0 data uploaded!).
    let mut tmp = [0u8; PAGE_SIZE];
    mm2.copy_in(as2, va + 2 * PAGE_SIZE_U64, &mut tmp).unwrap();
    assert_eq!(tmp, page_pattern(77, 2));

    // 2. Partial munmap of unfaulted lazy pages [4..8).
    mm2.munmap(&reg2, as2, va + 4 * PAGE_SIZE_U64, 4 * PAGE_SIZE_U64)
        .unwrap();

    // 3. Unmap unfaulted lazy pages [12..16) AND immediately map a brand-new anonymous VMA
    //    at the exact same VA, writing ONLY page 14 (leaving 12, 13, 15 untouched zero!).
    mm2.munmap(&reg2, as2, va + 12 * PAGE_SIZE_U64, 4 * PAGE_SIZE_U64)
        .unwrap();
    mm2.mmap_anonymous(
        &reg2,
        as2,
        va + 12 * PAGE_SIZE_U64,
        4 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    let new_p14 = page_pattern(999, 14);
    mm2.copy_out(as2, va + 14 * PAGE_SIZE_U64, &new_p14)
        .unwrap();

    // 4. Truncate lazily restored FileContent down to 4 pages, then regrow back to 16 pages!
    mm2.truncate_file(fc2, 4 * PAGE_SIZE_U64).unwrap();
    mm2.truncate_file(fc2, 16 * PAGE_SIZE_U64).unwrap();

    // Capture Delta S2 AND Full S3!
    let cap2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, as2)],
        file_contents: &[(1, fc2)],
        tables: &[],
        secrets_provider: None,
    };
    let s2_delta = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(JobId::new(1, 60), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();
    // Only page 14 (4 KiB) should be uploaded as new data; read-only page 2 must be false-dirt skipped!
    assert_eq!(s2_delta.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert_eq!(s2_delta.stats.false_dirty_pages, 1);

    let s3_full = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 60), HostArch::Arm64),
        &mut restored.lineage,
        |_| {},
    )
    .unwrap();

    // Verify BOTH s2_delta and s3_full in the extent tree!
    let base_page = va / PAGE_SIZE_U64;
    let as_oid = address_space_object_id(1);
    let fc_oid = file_content_object_id(1);
    for snap in [&s2_delta, &s3_full] {
        let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
            Arc::clone(&store),
            snap.manifest.memory_tree_root.unwrap(),
        );
        // Unmapped [4..8) MUST be absent!
        for p in 4..8u64 {
            assert!(
                reader.lookup_page(as_oid, base_page + p).unwrap().is_none(),
                "unmapped lazy page {p} must be removed"
            );
        }
        // Remapped anonymous pages 12, 13, 15 MUST NOT resurrect old S1 data!
        for p in [12u64, 13, 15] {
            assert!(
                reader
                    .read_page_bytes(as_oid, base_page + p)
                    .unwrap()
                    .is_none(),
                "remapped fresh anonymous page {p} must be zero/absent, not stale S1 data"
            );
        }
        // Newly written page 14 has exact new bytes!
        assert_eq!(
            reader
                .read_page_bytes(as_oid, base_page + 14)
                .unwrap()
                .unwrap()
                .as_slice(),
            new_p14.as_slice()
        );
        // Untouched lazy pages outside [4..8) and [12..16) remain intact!
        for p in [0u64, 2, 3, 8, 11, 16, 63] {
            assert_eq!(
                reader
                    .read_page_bytes(as_oid, base_page + p)
                    .unwrap()
                    .unwrap()
                    .as_slice(),
                page_pattern(77, p).as_slice()
            );
        }
        // FileContent [0..4) intact; truncated+regrown [4..16) MUST NOT resurrect pre-truncate bytes!
        for p in 0..4u64 {
            assert_eq!(
                reader
                    .read_page_bytes(fc_oid, p)
                    .unwrap()
                    .unwrap()
                    .as_slice(),
                page_pattern(88, p).as_slice()
            );
        }
        for p in 4..16u64 {
            assert!(
                reader.read_page_bytes(fc_oid, p).unwrap().is_none(),
                "truncated+regrown file page {p} must not resurrect stale S1 bytes"
            );
        }
    }

    mm2.destroy_address_space(&reg2, as2).unwrap();
    mm2.destroy_file_content(&reg2, fc2).unwrap();
    for lfc in restored.lazy_backing_files {
        mm2.destroy_file_content(&reg2, lfc).unwrap();
    }
}

#[test]
fn lazy_restore_invalidates_brk_shrink() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let brk_start = 0x4000_0000u64;
    let pages = 8u64;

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
    mm1.init_brk(as1, brk_start).unwrap();
    mm1.brk(&reg1, as1, brk_start + pages * PAGE_SIZE_U64)
        .unwrap();
    for p in 0..pages {
        mm1.copy_out(as1, brk_start + p * PAGE_SIZE_U64, &page_pattern(55, p))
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
        CaptureOptions::durable_full(JobId::new(1, 61), HostArch::Arm64),
        &mut lin1,
        |_| {},
    )
    .unwrap();
    mm1.destroy_address_space(&reg1, as1).unwrap();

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
        let mut r_opts = RestoreOptions::resume(1);
        r_opts.fetch_unit_pages = 1;
        SnapshotEngine::restore_snapshot(&store, &s1.manifest_id, r_opts, &mut r_in).unwrap()
    };
    let as2 = restored.restored_spaces[0].1;

    // Shrink the unfaulted lazy heap to 2 pages, grow it back, and write only page 5.
    mm2.brk(&reg2, as2, brk_start + 2 * PAGE_SIZE_U64).unwrap();
    mm2.brk(&reg2, as2, brk_start + pages * PAGE_SIZE_U64)
        .unwrap();
    let new_p5 = page_pattern(555, 5);
    mm2.copy_out(as2, brk_start + 5 * PAGE_SIZE_U64, &new_p5)
        .unwrap();
    let mut tmp = [0u8; PAGE_SIZE];
    mm2.copy_in(as2, brk_start + 3 * PAGE_SIZE_U64, &mut tmp)
        .unwrap();
    assert_eq!(tmp, [0u8; PAGE_SIZE], "regrown heap reads zero");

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
    let mut snaps = Vec::new();
    for opts in [
        CaptureOptions::durable_delta(JobId::new(1, 61), HostArch::Arm64),
        CaptureOptions::durable_full(JobId::new(1, 61), HostArch::Arm64),
    ] {
        snaps.push(
            SnapshotEngine::capture_snapshot(&cap2, &store, opts, &mut restored.lineage, |_| {})
                .unwrap(),
        );
    }
    let base_page = brk_start / PAGE_SIZE_U64;
    let as_oid = address_space_object_id(1);
    for snap in &snaps {
        let reader = rvisor_warden_snapshot::ExtentTreeReader::new(
            Arc::clone(&store),
            snap.manifest.memory_tree_root.unwrap(),
        );
        for p in 0..2u64 {
            assert_eq!(
                reader.read_page_bytes(as_oid, base_page + p).unwrap(),
                Some(page_pattern(55, p).to_vec()),
                "heap page {p} below the shrink point keeps its contents"
            );
        }
        for p in [2u64, 3, 4, 6, 7] {
            assert!(
                reader
                    .read_page_bytes(as_oid, base_page + p)
                    .unwrap()
                    .is_none(),
                "heap page {p} released by brk shrink must not resurrect stale bytes"
            );
        }
        assert_eq!(
            reader.read_page_bytes(as_oid, base_page + 5).unwrap(),
            Some(new_p5.to_vec())
        );
    }

    mm2.destroy_address_space(&reg2, as2).unwrap();
    for lfc in restored.lazy_backing_files {
        mm2.destroy_file_content(&reg2, lfc).unwrap();
    }
}

// ===========================================================================
// Test 14: Items #4 & #5 — ExtentTree hardening (MAX_TREE_DEPTH, cycles,
//          duplicate children, out-of-range child keys, uneven heights,
//          u64::MAX guards, cross-leaf overlap, full Peer JobId, chronological normalize)
// ===========================================================================

struct CyclicOverlayStore {
    inner: MemoryStore,
    override_id: BlobId,
    override_bytes: Vec<u8>,
}

impl BlobStore for CyclicOverlayStore {
    fn put(
        &self,
        id: &BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        if *id == self.override_id {
            return Ok(self.override_bytes.clone());
        }
        self.inner.get(id)
    }
    fn get_index(&self, id: &BlobId) -> Result<IndexEnvelope, rvisor_blob::BlobError> {
        if *id == self.override_id {
            return IndexEnvelope::decode(&self.override_bytes);
        }
        self.inner.get_index(id)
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

#[test]
fn extent_tree_hardening_validation_peer_jobid_and_chronological_normalize() {
    use rvisor_blob::{hash_data, hash_index};
    use rvisor_warden_snapshot::{
        ExtentBacking, ExtentEntry, ExtentKey, ExtentTreeConfig, ExtentTreeNode, ExtentTreeReader,
        ExtentTreeWriter, ExtentUpdate, InternalChild, MAX_TREE_DEPTH,
    };

    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let oid = address_space_object_id(1);

    // 1. ExtentBacking::Peer encodes & decodes full 80-bit JobId losslessly (shard + sequence)!
    let peer_job = JobId::new(0xBEEF, 0x1234_5678_9ABC_DEF0);
    let peer_entry = ExtentEntry::new(
        oid,
        42,
        2,
        ExtentBacking::Peer {
            worker_id: 0x7777,
            job_id: peer_job,
            placement_epoch: 9,
            extent_id: 55,
            start_page: 3,
            len: (2 * PAGE_SIZE) as u32,
        },
    );
    let peer_env = ExtentTreeNode::Leaf(vec![peer_entry])
        .to_envelope()
        .unwrap();
    let peer_dec = ExtentTreeNode::from_envelope(&peer_env).unwrap();
    assert_eq!(peer_dec, ExtentTreeNode::Leaf(vec![peer_entry]));

    let mut unsupported = peer_env;
    unsupported.payload[4..6].copy_from_slice(&0u16.to_le_bytes());
    assert!(matches!(
        ExtentTreeNode::from_envelope(&unsupported),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 2. Duplicate child BlobIds inside an Internal node MUST be rejected on encode & decode!
    let (leaf_a, _) = ExtentTreeNode::Leaf(vec![ExtentEntry::new(
        oid,
        0,
        1,
        ExtentBacking::Zero {
            len: PAGE_SIZE as u32,
        },
    )])
    .store_to(store.as_ref())
    .unwrap();
    let dup_internal = ExtentTreeNode::Internal(vec![
        InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: leaf_a,
        },
        InternalChild {
            first_key: ExtentKey::new(oid, 10),
            child: leaf_a,
        },
    ]);
    assert!(matches!(
        dup_internal.to_envelope(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 3. Cross-leaf overlap in `build_from_sorted` MUST be rejected!
    let b0 = hash_data(b"cross-leaf-blob");
    let small_cfg = ExtentTreeConfig {
        max_leaf_entries: 4,
        max_internal_children: 4,
    };
    let writer = ExtentTreeWriter::new(store.as_ref(), small_cfg).unwrap();
    let overlapping_cross_leaf = vec![
        ExtentEntry::new(oid, 0, 1, ExtentBacking::Zero { len: 4096 }),
        ExtentEntry::new(oid, 2, 1, ExtentBacking::Zero { len: 4096 }),
        ExtentEntry::new(oid, 4, 1, ExtentBacking::Zero { len: 4096 }),
        ExtentEntry::new(oid, 10, 10, ExtentBacking::Zero { len: 40960 }), // ends at 20
        ExtentEntry::new(oid, 15, 2, ExtentBacking::Zero { len: 8192 }), // starts in leaf 2 at 15 < 20!
    ];
    assert!(matches!(
        writer.build_from_sorted(&overlapping_cross_leaf),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 4. Reject tree exceeding MAX_TREE_DEPTH!
    let mut deep_id = leaf_a;
    for _ in 0..MAX_TREE_DEPTH {
        let (next_id, _) = ExtentTreeNode::Internal(vec![InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: deep_id,
        }])
        .store_to(store.as_ref())
        .unwrap();
        deep_id = next_id;
    }
    let deep_reader = ExtentTreeReader::new(Arc::clone(&store), deep_id);
    assert!(matches!(
        deep_reader.lookup_page(oid, 0),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
    assert!(matches!(
        deep_reader.collect_all(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
    assert!(matches!(
        deep_reader.height(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 5. Reject cycle (self-loop root)!
    let fake_root = hash_index(b"synthetic-cyclic-root");
    let cyclic_env = ExtentTreeNode::Internal(vec![InternalChild {
        first_key: ExtentKey::new(oid, 0),
        child: fake_root,
    }])
    .to_envelope()
    .unwrap();
    let cyclic_store: Arc<dyn BlobStore> = Arc::new(CyclicOverlayStore {
        inner: MemoryStore::new(),
        override_id: fake_root,
        override_bytes: cyclic_env.encode().unwrap(),
    });
    let cyclic_reader = ExtentTreeReader::new(cyclic_store, fake_root);
    assert!(matches!(
        cyclic_reader.lookup_page(oid, 0),
        Err(SnapshotError::InvalidExtentTree(_))
    ));
    assert!(matches!(
        cyclic_reader.collect_all(),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 6. Reject out-of-range child keys (leaf entry extending past next sibling separator)!
    let (bad_left_leaf, _) = ExtentTreeNode::Leaf(vec![ExtentEntry::new(
        oid,
        0,
        20, // extends to page 20 > right child first_key 10!
        ExtentBacking::Zero { len: 20 * 4096 },
    )])
    .store_to(store.as_ref())
    .unwrap();
    let (right_leaf, _) = ExtentTreeNode::Leaf(vec![ExtentEntry::new(
        oid,
        10,
        2,
        ExtentBacking::Zero { len: 8192 },
    )])
    .store_to(store.as_ref())
    .unwrap();
    let (bad_bounds_root, _) = ExtentTreeNode::Internal(vec![
        InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: bad_left_leaf,
        },
        InternalChild {
            first_key: ExtentKey::new(oid, 10),
            child: right_leaf,
        },
    ])
    .store_to(store.as_ref())
    .unwrap();
    let bad_bounds_reader = ExtentTreeReader::new(Arc::clone(&store), bad_bounds_root);
    assert!(matches!(
        bad_bounds_reader.lookup_page(oid, 5),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 7. Read branches of unequal height.
    let (deep_right_internal, _) = ExtentTreeNode::Internal(vec![InternalChild {
        first_key: ExtentKey::new(oid, 10),
        child: right_leaf,
    }])
    .store_to(store.as_ref())
    .unwrap();
    let (non_uniform_root, _) = ExtentTreeNode::Internal(vec![
        InternalChild {
            first_key: ExtentKey::new(oid, 0),
            child: leaf_a,
        },
        InternalChild {
            first_key: ExtentKey::new(oid, 10),
            child: deep_right_internal,
        },
    ])
    .store_to(store.as_ref())
    .unwrap();
    let non_uniform_reader = ExtentTreeReader::new(Arc::clone(&store), non_uniform_root);
    assert_eq!(non_uniform_reader.collect_all().unwrap().len(), 2);

    // 8. u64::MAX arithmetic guards + uniform height preservation across multi-level deletion!
    let entries_h3: Vec<ExtentEntry> = (0..32u64)
        .map(|i| {
            ExtentEntry::new(
                oid,
                i * 4,
                2,
                ExtentBacking::Blob {
                    blob_id: b0,
                    blob_offset: (i as u32) * 8192,
                    len: 8192,
                },
            )
        })
        .collect();
    let (root_h3, st_h3) = writer.build_from_sorted(&entries_h3).unwrap();
    assert_eq!(st_h3.tree_height, 3);
    // Delete entries 0..12 so left subtree collapses to 1 leaf while right subtree stays height 2 ->
    // writer MUST preserve uniform B-tree height so `collect_all` succeeds!
    let (root_after_del, _) = writer
        .apply_updates(Some(root_h3), &[ExtentUpdate::remove(oid, 0, 12 * 4)])
        .unwrap();
    let reader_after_del = ExtentTreeReader::new(Arc::clone(&store), root_after_del);
    assert_eq!(reader_after_del.collect_all().unwrap().len(), 20);
    // u64::MAX lookups never panic or wrap!
    assert_eq!(
        reader_after_del.read_page_bytes(oid, u64::MAX).unwrap(),
        None
    );
    assert!(matches!(
        reader_after_del.lookup_range(oid, u64::MAX, 1),
        Err(SnapshotError::InvalidExtentTree(_))
    ));

    // 9. Chronological overlapping `normalize_updates`:
    //    seq 0: [5..10) -> blob A
    //    seq 1: [0..20) -> blob B  (later update starts EARLIER — must overwrite seq 0!)
    //    seq 2: [3..7)  -> remove  (carves hole out of B)
    //    seq 3: [6..12) -> blob C  (overlaps hole [6..7) and B [7..12))
    let blob_a = hash_data(b"blob-A");
    let blob_b = hash_data(b"blob-B");
    let blob_c = hash_data(b"blob-C");
    let batch = [
        ExtentUpdate::set(
            oid,
            5,
            5,
            ExtentBacking::Blob {
                blob_id: blob_a,
                blob_offset: 0,
                len: 5 * 4096,
            },
        ),
        ExtentUpdate::set(
            oid,
            0,
            20,
            ExtentBacking::Blob {
                blob_id: blob_b,
                blob_offset: 0,
                len: 20 * 4096,
            },
        ),
        ExtentUpdate::remove(oid, 3, 4),
        ExtentUpdate::set(
            oid,
            6,
            6,
            ExtentBacking::Blob {
                blob_id: blob_c,
                blob_offset: 0,
                len: 6 * 4096,
            },
        ),
    ];
    let (norm_root, _) = writer.apply_updates(None, &batch).unwrap();
    let norm_reader = ExtentTreeReader::new(Arc::clone(&store), norm_root);
    let all = norm_reader.collect_all().unwrap();
    assert_eq!(
        all,
        vec![
            ExtentEntry::new(
                oid,
                0,
                3,
                ExtentBacking::Blob {
                    blob_id: blob_b,
                    blob_offset: 0,
                    len: 3 * 4096,
                }
            ),
            ExtentEntry::new(
                oid,
                6,
                6,
                ExtentBacking::Blob {
                    blob_id: blob_c,
                    blob_offset: 0,
                    len: 6 * 4096,
                }
            ),
            ExtentEntry::new(
                oid,
                12,
                8,
                ExtentBacking::Blob {
                    blob_id: blob_b,
                    blob_offset: 12 * 4096,
                    len: 8 * 4096,
                }
            ),
        ]
    );
}

// ===========================================================================
// Test 15: Items #7, #8, #9, #10, #11, #12 — blob_cap alignment, TableImageIndex
//          allocation cap, ChainedTableUpgrade real target schema & OOB error,
//          64-bit BlobProfile budget, O(resident) sparse 1 GiB STW capture,
//          and ExposureTracker zero-exposure guard
// ===========================================================================

struct OobDirectUpgrade;

impl MultiHopSchemaStep for OobDirectUpgrade {
    fn plan(
        &self,
        _source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        Ok(vec![
            ColumnUpgradePlan::DirectFromSource {
                source_col_idx: 99
            };
            target.columns.len()
        ])
    }
}

#[test]
fn hardening_blob_cap_table_cap_schema_profile_sparse_stw_and_exposure() {
    use rvisor_blob::{BlobSlice, hash_data};
    use rvisor_warden_snapshot::{
        ExtentBacking, ExtentEntry, ExtentTreeConfig, ExtentTreeReader, ExtentTreeWriter,
        MAX_TABLE_IMAGE_BYTES, MAX_TABLE_IMAGE_SLICES, TableImageIndex, TablePersistMode,
        file_content_object_id,
    };

    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    // --- Item #7: Misaligned or undersized `blob_cap` rejected cleanly ---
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
    let cap_in = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &[],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let lin = SnapshotLineage::new();
    for bad_cap in [0usize, 1024, 4095, 5000, 8193] {
        let mut opts = CaptureOptions::durable_delta(JobId::new(1, 70), HostArch::Arm64);
        opts.blob_cap = bad_cap;
        let err = SnapshotEngine::prepare_snapshot_stw(&cap_in, opts, &lin, |_| {});
        assert!(
            matches!(err, Err(SnapshotError::InvalidArgument(_))),
            "blob_cap {bad_cap} must be rejected"
        );
    }

    // --- Item #8: `TableImageIndex::read_blob_slices` rejects oversized allocation cap ---
    let fake_blob = hash_data(b"oversized-table-slice");
    let oversized_slices: Vec<BlobSlice> = (0..((MAX_TABLE_IMAGE_BYTES / (4 * 1024 * 1024)) + 2))
        .map(|_| BlobSlice {
            blob_id: fake_blob,
            offset: 0,
            len: 4 * 1024 * 1024,
        })
        .collect();
    let bad_idx = TableImageIndex {
        table_name: "evil".into(),
        kind_id: 1,
        schema_version: 1,
        schema_digest: 1,
        persist_mode: TablePersistMode::Full,
        base_slices: oversized_slices,
        delta_layers: Vec::new(),
    };
    assert!(matches!(
        bad_idx.load_base_bytes(store.as_ref()),
        Err(SnapshotError::InvalidManifest(_))
    ));
    // The write path refuses what restore would refuse, before any blob is written.
    let blobs_before = store.list(None).unwrap().len();
    assert!(matches!(
        bad_idx.store_to(store.as_ref()),
        Err(SnapshotError::InvalidManifest(_))
    ));
    let full_chain = TableImageIndex {
        base_slices: vec![
            BlobSlice {
                blob_id: fake_blob,
                offset: 0,
                len: 1,
            };
            MAX_TABLE_IMAGE_SLICES
        ],
        ..bad_idx.clone()
    };
    assert!(matches!(
        full_chain.append_delta(store.as_ref(), 4096, &[1u8]),
        Err(SnapshotError::InvalidManifest(_))
    ));
    assert_eq!(store.list(None).unwrap().len(), blobs_before);

    // --- Item #9: ChainedTableUpgrade uses real target schema without final `target_schema`
    //     AND returns Err (never panics) on out-of-bounds `DirectFromSource` ---
    {
        let (_base_id, _) = store.put_data(PREV_BUILD_V1_TABLE_BASE).unwrap();
        let idx_env = IndexEnvelope::decode(PREV_BUILD_V1_TABLE_INDEX).unwrap();
        let (_idx_id, _) = store.put_index(&idx_env).unwrap();
        let man_env = IndexEnvelope::decode(PREV_BUILD_V1_MANIFEST).unwrap();
        let (v1_manifest_id, _) = store.put_index(&man_env).unwrap();

        let q_v2 = QuiescenceDomain::new();
        let ts_v2 = TableSet::new(Arc::clone(&q_v2));
        let table_v2 = ts_v2.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            2,
        );
        let lock_v2 = table_v2
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let _ = table_v2
            .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v2.domain())
            .unwrap();
        let _ = table_v2
            .add_named_guarded_column::<WidgetExtraV2>(
                ColumnSpec::new("extra_v2"),
                lock_v2.domain(),
            )
            .unwrap();
        let v2_schema = table_v2.schema_descriptor();

        let q_v3 = QuiescenceDomain::new();
        let ts_v3 = TableSet::new(Arc::clone(&q_v3));
        let mut table_v3 = ts_v3.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            3,
        );
        let lock_v3 = table_v3
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let c_w = table_v3
            .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v3.domain())
            .unwrap();
        let c_v2 = table_v3
            .add_named_guarded_column::<WidgetExtraV2>(
                ColumnSpec::new("extra_v2"),
                lock_v3.domain(),
            )
            .unwrap();
        let c_v3 = table_v3
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("extra_v3"),
                lock_v3.domain(),
            )
            .unwrap();
        let c_z = table_v3
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("zero_added"),
                lock_v3.domain(),
            )
            .unwrap();

        // Notice final hop `2 -> 3` has `target_schema: None`! Must still succeed using real target schema!
        let mut sr = SchemaRegistry::new();
        sr.register_multi_hop_step(
            "widgets",
            1,
            2,
            Some(v2_schema.clone()),
            Box::new(WidgetV1ToV2Upgrade),
        );
        sr.register_multi_hop_step("widgets", 2, 3, None, Box::new(WidgetV2ToV3Upgrade));
        {
            let mut tgt = TableTarget::new("widgets", &mut table_v3);
            let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
            let mut r_in: RestoreInput<'_, MockPlatform> = RestoreInput {
                schema_registry: &sr,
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
            SnapshotEngine::restore_snapshot(
                &store,
                &v1_manifest_id,
                RestoreOptions::resume(3),
                &mut r_in,
            )
            .unwrap();
        }
        let mut rows = Vec::new();
        table_v3.for_each_live(|h| {
            let g = lock_v3.read(&table_v3, h).unwrap();
            rows.push((
                g.read(&c_w).id,
                g.read(&c_v2).scaled,
                g.read(&c_v3).tag,
                g.read(&c_z).tag,
            ));
        });
        rows.sort_unstable();
        assert_eq!(
            rows,
            vec![
                (10, 307, 10_307, 0),
                (20, 607, 10_607, 0),
                (30, 907, 10_907, 0)
            ]
        );

        // Out-of-bounds DirectFromSource index returns clean error (never panics).
        let q_v3_bad = QuiescenceDomain::new();
        let ts_v3_bad = TableSet::new(Arc::clone(&q_v3_bad));
        let mut table_v3_bad = ts_v3_bad.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            3,
        );
        let lock_v3_bad = table_v3_bad
            .add_padded_lock_column(LockLevel::ProcessTree)
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetRowV1>(
                ColumnSpec::new("widget"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetExtraV2>(
                ColumnSpec::new("extra_v2"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("extra_v3"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let _ = table_v3_bad
            .add_named_guarded_column::<WidgetExtraV3>(
                ColumnSpec::new("zero_added"),
                lock_v3_bad.domain(),
            )
            .unwrap();
        let mut bad_sr = SchemaRegistry::new();
        bad_sr.register_multi_hop_step(
            "widgets",
            1,
            2,
            Some(v2_schema),
            Box::new(OobDirectUpgrade),
        );
        bad_sr.register_multi_hop_step("widgets", 2, 3, None, Box::new(WidgetV2ToV3Upgrade));
        let mut tgt = TableTarget::new("widgets", &mut table_v3_bad);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut bad_in: RestoreInput<'_, MockPlatform> = RestoreInput {
            schema_registry: &bad_sr,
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
                RestoreOptions::resume(3),
                &mut bad_in
            ),
            Err(SnapshotError::SchemaUpgradeFailed { .. })
        ));
    }

    // --- Item #10: 64-bit budget `(1usize << 44)` must NOT truncate to 0 pages ---
    {
        let oid = address_space_object_id(9);
        let (blob_id, _) = store.put_data(&vec![0xCDu8; 4 * PAGE_SIZE]).unwrap();
        let writer = ExtentTreeWriter::new(store.as_ref(), ExtentTreeConfig::default()).unwrap();
        let (root, _) = writer
            .build_from_sorted(&[ExtentEntry::new(
                oid,
                100,
                4,
                ExtentBacking::Blob {
                    blob_id,
                    blob_offset: 0,
                    len: (4 * PAGE_SIZE) as u32,
                },
            )])
            .unwrap();
        let tree = ExtentTreeReader::new(Arc::clone(&store), root);
        let prof = BlobProfile::new("huge-budget", vec![LogicalPageRange::new(oid, 100, 4)]);
        let huge_budget = 1usize << 44; // `(1usize << 44) / 4096 == 1 << 32` -> previously truncated to 0!
        let resolved = prof.resolve(&tree, huge_budget).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].page_count, 4);
    }

    // --- Item #11: O(resident) STW capture across 1 GiB sparse VMA + 1 GiB sparse FileContent ---
    {
        let as_h = mm.create_address_space(&reg).unwrap();
        let va = 0x4000_0000u64;
        let one_gib = 1024u64 * 1024 * 1024;
        mm.mmap_anonymous(
            &reg,
            as_h,
            va,
            one_gib,
            rw_prot(),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        let p_first = page_pattern(111, 0);
        let p_last = page_pattern(111, 1);
        mm.copy_out(as_h, va, &p_first).unwrap();
        mm.copy_out(as_h, va + one_gib - PAGE_SIZE_U64, &p_last)
            .unwrap();

        let fc = mm.create_file_content_with_size(&reg, one_gib).unwrap();
        let f_last = page_pattern(222, 0);
        mm.write_file(fc, one_gib - PAGE_SIZE_U64, &f_last).unwrap();

        let sparse_in = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: None,
            mm: Some(&mm),
            address_spaces: &[(1, as_h)],
            file_contents: &[(1, fc)],
            tables: &[],
            secrets_provider: None,
        };
        let mut sparse_lin = SnapshotLineage::new();
        let t0 = Instant::now();
        let snap = SnapshotEngine::capture_snapshot(
            &sparse_in,
            &store,
            CaptureOptions::durable_delta(JobId::new(1, 71), HostArch::Arm64),
            &mut sparse_lin,
            |_| {},
        )
        .unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "O(resident) capture over 2 GiB of sparse holes took {:?}",
            t0.elapsed()
        );
        assert_eq!(snap.stats.memory_data_bytes_written, 3 * PAGE_SIZE_U64);

        let reader =
            ExtentTreeReader::new(Arc::clone(&store), snap.manifest.memory_tree_root.unwrap());
        let base_p = va / PAGE_SIZE_U64;
        let last_p = (va + one_gib - PAGE_SIZE_U64) / PAGE_SIZE_U64;
        assert_eq!(
            reader
                .read_page_bytes(address_space_object_id(1), base_p)
                .unwrap()
                .unwrap()
                .as_slice(),
            p_first.as_slice()
        );
        assert_eq!(
            reader
                .read_page_bytes(address_space_object_id(1), last_p)
                .unwrap()
                .unwrap()
                .as_slice(),
            p_last.as_slice()
        );
        assert_eq!(
            reader
                .read_page_bytes(file_content_object_id(1), (one_gib / PAGE_SIZE_U64) - 1)
                .unwrap()
                .unwrap()
                .as_slice(),
            f_last.as_slice()
        );

        mm.destroy_address_space(&reg, as_h).unwrap();
        mm.destroy_file_content(&reg, fc).unwrap();
    }

    // --- Item #12: ExposureTracker `exposure > 0` guard when budget == 0 ---
    {
        // `reclaim_notice_ms <= reclaim_reserve_ms` -> drain_exposure_budget_bytes() == Some(0).
        let zero_budget_policy =
            PassPolicy::spot_default(60_000, 0).with_spot_drain_budget(10_000, 10_000, 15_000);
        assert_eq!(zero_budget_policy.drain_exposure_budget_bytes(), Some(0));
        let mut tracker = ExposureTracker::new(zero_budget_policy, 0);
        assert!(
            tracker.is_within_budget(),
            "zero exposure must remain within budget even when drain budget is 0"
        );
        assert_eq!(tracker.evaluate_trigger(1_000_000), PassTrigger::None);

        // Once exposure > 0, budget == 0 immediately triggers ExposureBudgetExceeded!
        tracker.record_dirty_bytes(1);
        assert!(!tracker.is_within_budget());
        assert_eq!(
            tracker.evaluate_trigger(1_000_000),
            PassTrigger::ExposureBudgetExceeded {
                exposure_bytes: 1,
                budget_bytes: 0,
            }
        );
    }
}

#[test]
fn lazy_restore_keeps_private_file_links_across_restore_capture_restore() {
    use rvisor_warden_snapshot::file_content_object_id;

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
    let restore =
        |mm: &MmManager<MockPlatform>, reg: &rvisor_kernel_table::RegisteredThread, id: &BlobId| {
            let sr = SchemaRegistry::new();
            let clk = ClockRebase::new();
            let mut empty_tables: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
            let mut r_in = RestoreInput {
                schema_registry: &sr,
                clock_rebase: &clk,
                tasks: None,
                mm: Some(mm),
                thread: Some(reg),
                deferred: None,
                tables: &mut empty_tables,
                resource_rebuilders: &[],
                identity_hook: None,
                clone_hooks: &[],
            };
            let mut o = RestoreOptions::resume(1);
            o.fetch_unit_pages = 1;
            SnapshotEngine::restore_snapshot(&store, id, o, &mut r_in).unwrap()
        };
    let q1 = QuiescenceDomain::new();
    let tasks1 = TaskTables::new(Arc::clone(&q1)).unwrap();
    let stw1 = StopTheWorldCoordinator::new();
    let mm1 = new_mm(&q1);
    let reg1 = q1.register();
    let as1 = mm1.create_address_space(&reg1).unwrap();
    let fc1 = mm1.create_file_content(&reg1).unwrap();
    for p in 0..4u64 {
        mm1.write_file(fc1, p * PAGE_SIZE_U64, &page_pattern(44, p))
            .unwrap();
    }
    // Map file pages 1..4 so the link must carry a non-zero file offset.
    mm1.mmap_file(
        &reg1,
        as1,
        va,
        3 * PAGE_SIZE_U64,
        Prot::READ,
        MAP_PRIVATE | MAP_FIXED,
        fc1,
        PAGE_SIZE_U64,
    )
    .unwrap();
    let mut lin = SnapshotLineage::new();
    let cap = CaptureInput {
        tasks: &tasks1,
        stw: &stw1,
        quiescence: &q1,
        clock_rebase: None,
        mm: Some(&mm1),
        address_spaces: &[(1, as1)],
        file_contents: &[(1, fc1)],
        tables: &[],
        secrets_provider: None,
    };
    let s1 = SnapshotEngine::capture_snapshot(
        &cap,
        &store,
        CaptureOptions::durable_full(JobId::new(1, 62), HostArch::Arm64),
        &mut lin,
        |_| {},
    )
    .unwrap();

    let q2 = QuiescenceDomain::new();
    let tasks2 = TaskTables::new(Arc::clone(&q2)).unwrap();
    let stw2 = StopTheWorldCoordinator::new();
    let mm2 = new_mm(&q2);
    let reg2 = q2.register();
    let mut r2 = restore(&mm2, &reg2, &s1.manifest_id);
    let (as2, fc2) = (r2.restored_spaces[0].1, r2.restored_files[0].1);
    let cap2 = CaptureInput {
        tasks: &tasks2,
        stw: &stw2,
        quiescence: &q2,
        clock_rebase: None,
        mm: Some(&mm2),
        address_spaces: &[(1, as2)],
        file_contents: &[(1, fc2)],
        tables: &[],
        secrets_provider: None,
    };
    for (name, opts) in [
        (
            "delta",
            CaptureOptions::durable_delta(JobId::new(1, 62), HostArch::Arm64),
        ),
        (
            "full",
            CaptureOptions::durable_full(JobId::new(1, 62), HostArch::Arm64),
        ),
    ] {
        let s2 =
            SnapshotEngine::capture_snapshot(&cap2, &store, opts, &mut r2.lineage, |_| {}).unwrap();
        let q3 = QuiescenceDomain::new();
        let mm3 = new_mm(&q3);
        let reg3 = q3.register();
        let r3 = restore(&mm3, &reg3, &s2.manifest_id);
        let vma = s2.manifest.memory_spaces[0]
            .vmas
            .iter()
            .find(|v| v.start == va)
            .unwrap();
        assert_eq!(
            vma.file_object_id,
            Some(file_content_object_id(1)),
            "{name}: VMA lost its file"
        );
        assert_eq!(vma.file_offset, PAGE_SIZE_U64, "{name}");
        let mut buf = [0u8; PAGE_SIZE];
        for p in 0..3u64 {
            mm3.copy_in(r3.restored_spaces[0].1, va + p * PAGE_SIZE_U64, &mut buf)
                .unwrap();
            assert_eq!(
                buf,
                page_pattern(44, p + 1),
                "{name}: unfaulted private file page {p}"
            );
        }
    }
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

// ===========================================================================
// Issue #268: the live task's signal state reaches the manifest
// ===========================================================================

#[test]
fn live_task_signal_state_is_captured_and_refused_when_it_cannot_be() {
    use rvisor_kernel_abi::signal::{
        KernelSigAction, SA_ONSTACK, SA_RESTORER, SIG_BLOCK, SIGKILL, SIGTERM, SIGUSR1, SigInfo,
        SigSet,
    };

    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = Arc::new(TaskTables::new(Arc::clone(&q)).unwrap());
    let stw = StopTheWorldCoordinator::new();
    let mm = MmManager::new(
        &ts,
        Arc::new(ExtentPool::new()),
        MockPlatform::new(),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let va = 0x4000_0000u64;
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

    let init = tasks
        .spawn_init_process(
            &reg,
            TaskHandleSet {
                address_space: as_h,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();
    let tg = init.thread_group;
    let mut owner = init.owner;
    let term = KernelSigAction {
        handler: 0x40_1000,
        flags: SA_RESTORER | SA_ONSTACK,
        restorer: 0x40_2000,
        mask: SigSet::of(SIGUSR1),
    };
    tasks.sigaction(tg, SIGTERM, Some(term), &reg).unwrap();
    tasks
        .sigprocmask(&mut owner, SIG_BLOCK, Some(SigSet::of(SIGUSR1)))
        .unwrap();
    tasks
        .queue_task_signal(init.task, SIGUSR1, SigInfo::default(), &reg)
        .unwrap();
    let rt_info = SigInfo {
        code: -1,
        fields: [0x5A; 112],
        ..SigInfo::default()
    };
    tasks
        .sigprocmask(&mut owner, SIG_BLOCK, Some(SigSet::of(40)))
        .unwrap();
    tasks.queue_group_signal(tg, 40, rt_info, &reg).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let runner = {
        let (tasks, q, stop) = (Arc::clone(&tasks), Arc::clone(&q), Arc::clone(&stop));
        thread::spawn(move || {
            let mut reg = q.register();
            while !stop.load(Ordering::Acquire) {
                let (o, _) = tasks.park_if_stop_requested(owner, &mut reg);
                owner = o;
                thread::sleep(Duration::from_micros(200));
            }
            tasks.exit_task(owner, 0, &reg);
        })
    };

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
    let job = JobId::new(1, 268);
    let committed = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(job, HostArch::Arm64),
        &mut SnapshotLineage::new(),
        |_| {},
    )
    .unwrap();
    let manifest = SnapshotManifest::load(store.as_ref(), &committed.manifest_id).unwrap();
    assert_eq!(manifest, committed.manifest);
    assert_eq!(
        manifest.parts,
        SnapshotParts::MEMORY,
        "no table images or filesystem roots were given, so FILESYSTEM is not claimed"
    );
    let [task] = manifest.live_tasks.as_slice() else {
        panic!("one live task, got {:?}", manifest.live_tasks.len());
    };
    assert_eq!(
        task.private_state.blocked_mask,
        SigSet::of(SIGUSR1).0 | SigSet::of(40).0
    );
    let process = &task.process;
    assert_eq!(process.actions.len(), 1);
    assert_eq!(process.actions[0].0, SIGTERM);
    assert_eq!(process.actions[0].1.to_abi(), term);
    assert_eq!(
        process
            .task_pending
            .iter()
            .map(|i| i.signo)
            .collect::<Vec<_>>(),
        [SIGUSR1]
    );
    let [group] = process.group_pending.as_slice() else {
        panic!("one group signal, got {:?}", process.group_pending);
    };
    assert_eq!(
        (group.signo, group.code, group.fields),
        (40, -1, [0x5A; 112])
    );

    let mut v1 = manifest.clone();
    v1.format_version = 1;
    assert!(
        matches!(v1.validate(), Err(SnapshotError::InvalidManifest(ref m)) if m.contains("version 1")),
        "{:?}",
        v1.validate()
    );
    let mut env = manifest.to_envelope().unwrap();
    env.payload[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        SnapshotManifest::from_envelope(&env),
        Err(SnapshotError::InvalidManifest(ref m)) if m.contains("version 1")
    ));

    tasks
        .queue_group_signal(tg, SIGKILL, SigInfo::default(), &reg)
        .unwrap();
    let refused = SnapshotEngine::capture_snapshot(
        &input,
        &store,
        CaptureOptions::durable_full(job, HostArch::Arm64),
        &mut SnapshotLineage::new(),
        |_| {},
    );
    assert!(
        matches!(refused, Err(SnapshotError::UnsupportedTaskState(_))),
        "{:?}",
        refused.map(|c| c.manifest_id)
    );
    assert!(!stw.is_world_stopped());

    stop.store(true, Ordering::Release);
    runner.join().unwrap();
    mm.destroy_address_space(&reg, as_h).unwrap();
}

#[test]
fn warm_bulk_map_resume_clone_cow_sparse_and_subsequent_delta() {
    let _host = test_host();

    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new();
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig::default(),
    )
    .unwrap();
    let reg = q.register();
    let stw = StopTheWorldCoordinator::new();
    let clk = ClockRebase::new();
    let sr = SchemaRegistry::new();

    let as_h = mm.create_address_space(&reg).unwrap();
    let total_pages = 32u64;
    let va = mm
        .mmap_anonymous(
            &reg,
            as_h,
            0x2000_0000,
            total_pages * PAGE_SIZE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    for p in 0..total_pages {
        mm.copy_out(as_h, va + p * PAGE_SIZE_U64, &page_pattern(1, p))
            .unwrap();
    }

    let mut lineage = SnapshotLineage::new();
    let mut cap_opts = CaptureOptions::durable_full(JobId::new(9, 1), HostArch::Arm64);
    cap_opts.parts = SnapshotParts::MEMORY;
    let spaces = [(1u64, as_h)];
    let empty_tables: [&dyn rvisor_warden_snapshot::SnapshotTableSource; 0] = [];
    let cap_in = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: Some(&clk),
        mm: Some(&mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &empty_tables,
        secrets_provider: None,
    };
    let full =
        SnapshotEngine::capture_snapshot(&cap_in, &store, cap_opts, &mut lineage, |_| {}).unwrap();
    mm.destroy_address_space(&reg, as_h).unwrap();

    // Build a partial/sparse BlobProfile covering [0..12) and [20..28) (20 of 32 pages),
    // leaving [12..20) and [28..32) non-preloaded to verify demand-faulting on gaps.
    let space_oid = full.manifest.memory_spaces[0].object_id;
    let base_page = va / PAGE_SIZE_U64;
    let profile = BlobProfile::new(
        "sparse-bulk-map-test",
        vec![
            LogicalPageRange::new(space_oid, base_page, 12),
            LogicalPageRange::new(space_oid, base_page + 20, 8),
        ],
    );

    // 1. RestoreMode::Resume with bulk_map_preloaded = true.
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
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(profile.clone());
    r_opts.bulk_map_preloaded = true;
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
    let mut res =
        SnapshotEngine::restore_snapshot(&store, &full.manifest_id, r_opts, &mut r_in).unwrap();
    assert_eq!(res.preload_report.pages_preloaded, 20);
    assert_eq!(res.preload_report.pages_bulk_mapped, 20);
    assert_eq!(
        res.warm_cache.as_ref().unwrap().len(),
        0,
        "bulk-mapped anonymous VMA pages should be evicted from WarmPageCache staging"
    );

    let ras = res.restored_spaces[0].1;
    let mut buf = [0u8; PAGE_SIZE];

    // Read all 20 preloaded pages -> ZERO page_in_calls and ZERO blob_reads!
    for p in (0..12u64).chain(20..28u64) {
        assert_eq!(
            mm2.installed_prot(ras, va + p * PAGE_SIZE_U64).unwrap(),
            Some(Prot::READ),
            "bulk-mapped MAP_PRIVATE RW page must be installed read-only (CoW)"
        );
        mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, page_pattern(1, p));
    }
    let page_in_before_gaps: u64 = res.backings.iter().map(|b| b.stats().page_in_calls).sum();
    let blob_reads_before_gaps: u64 = res.backings.iter().map(|b| b.stats().blob_reads).sum();
    assert_eq!(
        page_in_before_gaps, 0,
        "reading bulk-mapped preloaded pages must incur 0 page_in_calls"
    );
    assert_eq!(blob_reads_before_gaps, 0);

    // Non-preloaded gap pages [12..20) and [28..32) are not yet installed and demand-fault cleanly.
    assert_eq!(
        mm2.installed_prot(ras, va + 12 * PAGE_SIZE_U64).unwrap(),
        None
    );
    for p in (12..20u64).chain(28..32u64) {
        mm2.copy_in(ras, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        assert_eq!(buf, page_pattern(1, p));
    }
    let page_in_after_gaps: u64 = res.backings.iter().map(|b| b.stats().page_in_calls).sum();
    assert!(
        page_in_after_gaps > 0,
        "non-preloaded gap pages must demand-fault through SnapshotExtentBacking"
    );

    // Write to bulk-mapped private pages 2 and 21 -> CoW breaks without mutating lazy_fc!
    let mutated_2 = page_pattern(99, 2);
    let mutated_21 = page_pattern(99, 21);
    mm2.copy_out(ras, va + 2 * PAGE_SIZE_U64, &mutated_2)
        .unwrap();
    mm2.copy_out(ras, va + 21 * PAGE_SIZE_U64, &mutated_21)
        .unwrap();
    let lazy_fc = res.lazy_backing_files[0];
    let mut fc_check = [0u8; PAGE_SIZE];
    mm2.read_file(lazy_fc, 2 * PAGE_SIZE_U64, &mut fc_check)
        .unwrap();
    assert_eq!(
        fc_check,
        page_pattern(1, 2),
        "MAP_PRIVATE CoW write after warm bulk-map must not mutate underlying FileContent"
    );

    // Take a subsequent Delta snapshot after warm bulk-mapped restore + writes!
    let mut delta_opts = CaptureOptions::durable_delta(JobId::new(9, 1), HostArch::Arm64);
    delta_opts.parts = SnapshotParts::MEMORY;
    let spaces2 = [(1u64, ras)];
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
    assert_eq!(
        delta.stats.dirty_pages_committed, 2,
        "subsequent Delta after warm bulk-map must commit exactly the 2 written pages"
    );

    // Destroy ras + lazy_backing_files -> zero leaked frames!
    mm2.destroy_address_space(&reg2, ras).unwrap();
    for fc in res.lazy_backing_files {
        mm2.destroy_file_content(&reg2, fc).unwrap();
    }
    assert_eq!(
        pool2.live_frames(),
        1,
        "only shared trampoline frame should remain after teardown"
    );

    // 2. RestoreMode::Clone from the Delta with bulk_map_preloaded = true and verify all 32 pages!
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
    let mut c_opts = RestoreOptions::clone_sandbox(1, JobId::new(9, 2), Some("10.0.0.2/32".into()));
    c_opts.preload_profile = Some(profile);
    c_opts.bulk_map_preloaded = true;
    let mut empty_targets3: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 0] = [];
    let mut c_in = RestoreInput {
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
    let clone_res =
        SnapshotEngine::restore_snapshot(&store, &delta.manifest_id, c_opts, &mut c_in).unwrap();
    assert_eq!(clone_res.preload_report.pages_bulk_mapped, 20);
    assert!(clone_res.reseeded_rng_seed.is_some());

    let cas = clone_res.restored_spaces[0].1;
    for p in 0..total_pages {
        mm3.copy_in(cas, va + p * PAGE_SIZE_U64, &mut buf).unwrap();
        let expected = match p {
            2 => mutated_2,
            21 => mutated_21,
            _ => page_pattern(1, p),
        };
        assert_eq!(
            buf, expected,
            "page {p} mismatch after Delta + Clone bulk-map"
        );
    }
    mm3.destroy_address_space(&reg3, cas).unwrap();
    for fc in clone_res.lazy_backing_files {
        mm3.destroy_file_content(&reg3, fc).unwrap();
    }
    assert_eq!(pool3.live_frames(), 1);
}

#[test]
fn snapshot_and_in_memory_fork_refuse_an_address_space_with_a_device_mapping() {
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
    let as_h = mm.create_address_space(&reg).unwrap();
    let hold: Arc<dyn Send + Sync> = Arc::new(());
    let device = DeviceMapping {
        device_id: 3,
        offset: 0,
        cache_mode: CacheMode::Uncached,
        path: Some(Arc::from("/dev/nvidia0")),
        io: None,
        hold: Arc::clone(&hold),
    };
    let va = 0x7000_0000u64;
    let flags = MAP_SHARED | MAP_FIXED;
    mm.mmap_device(
        &reg,
        as_h,
        va,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        flags,
        true,
        device,
    )
    .unwrap();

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
    let opts = CaptureOptions::durable_delta(JobId::new(1, 31), HostArch::Arm64);
    let lineage = SnapshotLineage::new();
    let refused = SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {});
    assert!(
        matches!(&refused, Err(SnapshotError::InvalidArgument(m)) if m.contains("device mapping")),
        "{:?}",
        refused.err()
    );
    assert!(!stw.is_world_stopped());

    let forked = SnapshotEngine::fork_in_memory(
        &mm,
        &tasks,
        &stw,
        &q,
        &reg,
        None,
        &[(1, as_h)],
        &[],
        JobId::new(1, 501),
        None,
        Duration::from_secs(2),
        None,
        &[],
        |_| {},
    );
    assert!(
        matches!(&forked, Err(SnapshotError::InvalidArgument(m)) if m.contains("device mapping"))
    );
    assert!(!stw.is_world_stopped());

    // Once the device mapping is gone the same space snapshots again.
    mm.munmap(&reg, as_h, va, 2 * PAGE_SIZE_U64).unwrap();
    assert_eq!(Arc::strong_count(&hold), 1);
    let opts = CaptureOptions::durable_delta(JobId::new(1, 32), HostArch::Arm64);
    assert!(SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {}).is_ok());
    mm.destroy_address_space(&reg, as_h).unwrap();
}

#[test]
fn capture_populates_manifest_guest_cpu_and_rejects_arch_mismatch() {
    let _h = test_host();
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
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
    let stw = StopTheWorldCoordinator::new();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let lineage = SnapshotLineage::new();

    let spaces = [(1u64, as_h)];
    let input = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: &q,
        clock_rebase: None,
        mm: Some(&mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    let x86_cpu =
        rvisor_warden_snapshot::GuestCpuFeatures::X86_64(rvisor_kernel_arch::x86_64::CpuFeatures {
            leaf1_edx: 1 << 26,
            clflush_size: 8,
            phys_addr_bits: 39,
            virt_addr_bits: 48,
            ..rvisor_kernel_arch::x86_64::CpuFeatures::default()
        });
    let mut opts = CaptureOptions::durable_full(JobId::new(1, 960), HostArch::X86_64);
    opts.guest_cpu = Some(x86_cpu);

    let frozen = SnapshotEngine::prepare_snapshot_stw(&input, opts, &lineage, |_| {})
        .expect("capture with matching guest_cpu arch");
    let committed = frozen.commit_to_store(&store).expect("commit snapshot");
    assert_eq!(committed.manifest.guest_cpu, Some(x86_cpu));

    let reloaded = SnapshotManifest::load(store.as_ref(), &committed.manifest_id)
        .expect("reload committed manifest");
    assert_eq!(reloaded.guest_cpu, Some(x86_cpu));

    // Cross-arch mismatch between CaptureOptions.arch and CaptureOptions.guest_cpu must be
    // rejected before stopping the world.
    let mut bad_opts = CaptureOptions::durable_full(JobId::new(1, 961), HostArch::X86_64);
    bad_opts.guest_cpu = Some(rvisor_warden_snapshot::GuestCpuFeatures::Arm64(
        rvisor_kernel_arch::arm64::CpuFeatures::default(),
    ));
    let err = SnapshotEngine::prepare_snapshot_stw(&input, bad_opts, &lineage, |_| {})
        .err()
        .expect("mismatched guest_cpu arch must fail");
    assert!(
        matches!(err, SnapshotError::InvalidManifest(_)),
        "expected InvalidManifest, got {err:?}"
    );
    assert!(!stw.is_world_stopped());

    mm.destroy_address_space(&reg, as_h).unwrap();
}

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
