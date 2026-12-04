#![forbid(unsafe_code)]
#![allow(dead_code)]

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_table::{
    ColumnDescriptor, ColumnUpgradePlan, PersistError, TableSchemaDescriptor, define_plain,
};
use rvisor_warden_snapshot::{MigrationRowView, MultiHopSchemaStep};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

pub const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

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

pub struct SnapshotTestHost {
    next_region_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, HostRegionState>>,
    mono_offset_ns: AtomicU64,
    realtime_base_ns: AtomicU64,
    rng_counter: AtomicU64,
    start: Instant,
}

impl SnapshotTestHost {
    pub fn new() -> Self {
        Self {
            next_region_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            mono_offset_ns: AtomicU64::new(1_000_000_000_000),
            realtime_base_ns: AtomicU64::new(1_760_000_000_000_000_000),
            rng_counter: AtomicU64::new(0x1234_5678_9abc_def0),
            start: Instant::now(),
        }
    }

    pub fn set_clocks(&self, mono_offset_ns: u64, realtime_base_ns: u64) {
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

pub fn test_host() -> &'static SnapshotTestHost {
    let h = TEST_HOST.get_or_init(SnapshotTestHost::new);
    let _ = init_host(h);
    h
}

pub struct MockPlatform {
    caps: PlatformCaps,
    layout: AddressSpaceLayout,
    next_space_id: AtomicU64,
    map_calls: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, Prot>>>>,
}

impl MockPlatform {
    pub fn new() -> Arc<Self> {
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

    pub fn map_calls(&self) -> u64 {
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
pub struct TempDirGuard {
    pub path: PathBuf,
}

impl TempDirGuard {
    pub fn new(tag: &str) -> Self {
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
    pub struct WidgetRowV1 {
        pub id: u64,
        pub value: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct WidgetExtraV2 {
        pub scaled: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct WidgetExtraV3 {
        pub tag: u64,
    }
}

pub fn page_pattern(step: u64, page: u64) -> [u8; PAGE_SIZE] {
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

pub fn rw_prot() -> Prot {
    Prot::READ.union(Prot::WRITE)
}

/// Committed previous-build v1 binary snapshot fixtures (captured from a v1
/// `Table<Task>` with `schema_version = 1`, `chunk_shift = 4`, single persisted
/// column `"widget": WidgetRowV1 { id, value }`, 3 live rows: (10, 100), (20, 200), (30, 300)).
pub const PREV_BUILD_V1_TABLE_BASE: &[u8] =
    include_bytes!("../fixtures/prev_build_v1/table_base.bin");
pub const PREV_BUILD_V1_TABLE_INDEX: &[u8] =
    include_bytes!("../fixtures/prev_build_v1/table_index.rvix");
pub const PREV_BUILD_V1_MANIFEST: &[u8] = include_bytes!("../fixtures/prev_build_v1/manifest.rvix");

pub struct WidgetV1ToV2Upgrade;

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

pub struct WidgetV2ToV3Upgrade;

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
