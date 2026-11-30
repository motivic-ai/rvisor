#![forbid(unsafe_code)]

//! Integration tests for M8 U4 (add-then-switch schema activation lifecycle &
//! migration audit) and M8 U8 (offline zero-copy template schema upgrade,
//! `contracts.md` §9 hazard `B:F10.4`).

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, DEFAULT_BLOB_CAP, LocalDirStore, MemoryStore,
};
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
    ColumnDescriptor, ColumnKind, ColumnSpec, ColumnUpgradePlan, PersistError, QuiescenceDomain,
    SNAPSHOT_PAGE_SIZE, TableConfig, TableSchemaDescriptor, TableSet, define_plain,
    inspect_snapshot,
};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, ExtentBacking, ExtentTreeNode, MigrationRowView,
    MultiHopSchemaStep, RestoreInput, RestoreOptions, SchemaPhase, SchemaRegistry, SnapshotEngine,
    SnapshotError, SnapshotLineage, SnapshotManifest, SnapshotMode, SnapshotParts, TableImageIndex,
    TableSource, TableTarget, TemplateUpgradeOptions, upgrade_template_snapshot,
};

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

// ===========================================================================
// Safe (#![forbid(unsafe_code)]) Test Host + MockPlatform + TrackingBlobStore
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
        _src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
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

/// Wrapper around any `BlobStore` recording every read/write `BlobId` so U8 tests
/// can prove zero-copy reuse of all guest memory blobs and zero-write idempotency.
struct TrackingBlobStore {
    inner: Arc<dyn BlobStore>,
    puts: Mutex<Vec<BlobId>>,
    gets: Mutex<Vec<BlobId>>,
    get_ranges: Mutex<Vec<BlobId>>,
}

impl TrackingBlobStore {
    fn new(inner: Arc<dyn BlobStore>) -> Self {
        Self {
            inner,
            puts: Mutex::new(Vec::new()),
            gets: Mutex::new(Vec::new()),
            get_ranges: Mutex::new(Vec::new()),
        }
    }

    fn reset_counts(&self) {
        self.puts.lock().unwrap().clear();
        self.gets.lock().unwrap().clear();
        self.get_ranges.lock().unwrap().clear();
    }

    fn puts(&self) -> Vec<BlobId> {
        self.puts.lock().unwrap().clone()
    }

    fn data_reads(&self) -> Vec<BlobId> {
        let mut out = Vec::new();
        for id in self.gets.lock().unwrap().iter() {
            if id.tag.class() == BlobClass::Data {
                out.push(*id);
            }
        }
        for id in self.get_ranges.lock().unwrap().iter() {
            if id.tag.class() == BlobClass::Data {
                out.push(*id);
            }
        }
        out
    }
}

impl BlobStore for TrackingBlobStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.puts.lock().unwrap().push(*id);
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.gets.lock().unwrap().push(*id);
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.get_ranges.lock().unwrap().push(*id);
        self.inner.get_range(id, offset, len)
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

/// Unique RAII-cleaned temporary directory (shared-machine test isolation).
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-schema-u4-u8-{prefix}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn rw_prot() -> Prot {
    Prot::READ.union(Prot::WRITE)
}

// ===========================================================================
// Test Table Row Types & Multi-Hop Upgrade Steps (v1 -> v2 -> v3)
// ===========================================================================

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

fn collect_memory_data_blobs(store: &dyn BlobStore, root: BlobId) -> HashSet<BlobId> {
    let mut data_blobs = HashSet::new();
    let mut stack = vec![root];
    let mut visited = HashSet::new();
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        match ExtentTreeNode::load_from(store, &id).unwrap() {
            ExtentTreeNode::Internal(children) => {
                for c in children {
                    stack.push(c.child);
                }
            }
            ExtentTreeNode::Leaf(entries) => {
                for e in entries {
                    if let ExtentBacking::Blob { blob_id, .. } = e.backing {
                        data_blobs.insert(blob_id);
                    }
                }
            }
        }
    }
    data_blobs
}

// ===========================================================================
// U4 Tests: Add-then-switch schema activation lifecycle & migration audit
// ===========================================================================

#[test]
fn u4_valid_add_then_switch_progression_and_invalid_transition_rejection() {
    let mut reg = SchemaRegistry::new();

    // Initial activation MUST start in SchemaPhase::Added.
    assert!(matches!(
        reg.register_activation("widgets", "bad_start_switched", 2, SchemaPhase::Switched),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));
    assert!(matches!(
        reg.register_activation("widgets", "bad_start_retired", 2, SchemaPhase::Retired),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));

    // Valid monotonic progression: Added (2) -> Switched (3) -> Retired (4).
    let s1 = reg
        .register_activation("widgets", "extra_v2", 2, SchemaPhase::Added)
        .unwrap();
    assert_eq!(s1.current_phase, SchemaPhase::Added);
    assert!(s1.current_phase.is_dual_write());
    assert_eq!(s1.added_epoch, 2);
    assert_eq!(s1.switched_epoch, None);
    assert_eq!(s1.retired_epoch, None);

    // Reject skip: Added -> Retired.
    assert!(matches!(
        reg.register_activation("widgets", "extra_v2", 3, SchemaPhase::Retired),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));
    // Reject duplicate phase: Added -> Added.
    assert!(matches!(
        reg.register_activation("widgets", "extra_v2", 3, SchemaPhase::Added),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));
    // Reject same/decreasing epoch: Added(2) -> Switched(2) or Switched(1).
    assert!(matches!(
        reg.register_activation("widgets", "extra_v2", 2, SchemaPhase::Switched),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));
    assert!(matches!(
        reg.register_activation("widgets", "extra_v2", 1, SchemaPhase::Switched),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));

    // Advance Added (2) -> Switched (3).
    let s2 = reg
        .register_activation("widgets", "extra_v2", 3, SchemaPhase::Switched)
        .unwrap();
    assert_eq!(s2.current_phase, SchemaPhase::Switched);
    assert!(s2.current_phase.is_active());
    assert_eq!(s2.switched_epoch, Some(3));

    // Reject downgrade: Switched -> Added.
    assert!(matches!(
        reg.register_activation("widgets", "extra_v2", 4, SchemaPhase::Added),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));

    // Advance Switched (3) -> Retired (4).
    let s3 = reg
        .register_activation("widgets", "extra_v2", 4, SchemaPhase::Retired)
        .unwrap();
    assert_eq!(s3.current_phase, SchemaPhase::Retired);
    assert!(s3.current_phase.is_retired());
    assert_eq!(s3.retired_epoch, Some(4));

    // Reject any further transition from Retired (downgrade or duplicate).
    assert!(matches!(
        reg.register_activation("widgets", "extra_v2", 5, SchemaPhase::Switched),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));
    assert!(matches!(
        reg.register_activation("widgets", "extra_v2", 5, SchemaPhase::Retired),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));

    // Point-in-time phase queries across epochs.
    let state = reg.activation_state("widgets", "extra_v2").unwrap();
    assert_eq!(state.phase_at_epoch(1), None);
    assert_eq!(state.phase_at_epoch(2), Some(SchemaPhase::Added));
    assert_eq!(state.phase_at_epoch(3), Some(SchemaPhase::Switched));
    assert_eq!(state.phase_at_epoch(4), Some(SchemaPhase::Retired));
    assert_eq!(state.phase_at_epoch(99), Some(SchemaPhase::Retired));
}

#[test]
fn u4_multi_hop_activation_plan_audit_and_roll_forward_enforcement() {
    let _h = test_host();
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));

    let make_schema = |version: u32| {
        let t = ts.create_table_with_schema_version::<Task>(
            TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            },
            version,
        );
        t.schema_descriptor()
    };

    let mut reg = SchemaRegistry::new();
    reg.register_additive_zero("widgets", 1, 2, Some(make_schema(2)), false);
    reg.register_additive_zero("widgets", 2, 3, Some(make_schema(3)), false);
    reg.register_additive_zero("widgets", 3, 4, Some(make_schema(4)), false);

    // Feature A: Added(2) -> Switched(3) -> Retired(4)
    reg.register_activation("widgets", "feat_legacy", 2, SchemaPhase::Added)
        .unwrap();
    reg.register_activation("widgets", "feat_legacy", 3, SchemaPhase::Switched)
        .unwrap();
    reg.register_activation("widgets", "feat_legacy", 4, SchemaPhase::Retired)
        .unwrap();

    // Feature B: Added(3) -> Switched(4) (active at epoch 4)
    reg.register_activation("widgets", "feat_active", 3, SchemaPhase::Added)
        .unwrap();
    reg.register_activation("widgets", "feat_active", 4, SchemaPhase::Switched)
        .unwrap();

    // Feature C: Added(4) (dual-write at epoch 4)
    reg.register_activation("widgets", "feat_dual", 4, SchemaPhase::Added)
        .unwrap();

    // Multi-hop plan 1 -> 4.
    let plan = reg.plan_activation("widgets", 1, 4).unwrap();
    assert_eq!(plan.step_count(), 3);
    assert!(!plan.is_noop());
    assert_eq!(
        plan.hops
            .iter()
            .map(|h| (h.from_epoch, h.to_epoch))
            .collect::<Vec<_>>(),
        vec![(1, 2), (2, 3), (3, 4)]
    );
    assert_eq!(plan.dual_write_features, vec!["feat_dual"]);
    assert_eq!(plan.active_features, vec!["feat_active"]);
    assert_eq!(plan.retired_features, vec!["feat_legacy"]);
    assert_eq!(plan.transitions_in_range.len(), 6);

    // No-op plan 4 -> 4.
    let noop = reg.plan_activation("widgets", 4, 4).unwrap();
    assert!(noop.is_noop());
    assert_eq!(noop.step_count(), 0);

    // Multi-table audit.
    reg.register_additive_zero("fds", 2, 4, Some(make_schema(4)), false);
    let audit = reg
        .audit_migration(&[("widgets", 1), ("fds", 2)], 4)
        .unwrap();
    assert_eq!(audit.total_steps, 4);
    assert_eq!(
        audit.all_dual_write_features(),
        vec![("widgets", "feat_dual")]
    );
    assert_eq!(
        audit.all_active_features(),
        vec![("widgets", "feat_active")]
    );
    assert_eq!(
        audit.all_retired_features(),
        vec![("widgets", "feat_legacy")]
    );

    // Roll-forward-only enforcement: downgrade MUST fail.
    assert!(matches!(
        reg.plan_activation("widgets", 4, 2),
        Err(SnapshotError::SchemaUpgradeFailed {
            from_epoch: 4,
            to_epoch: 2,
            ..
        })
    ));

    // Gap rejection: epoch 4 -> 5 is unregistered.
    assert!(matches!(
        reg.plan_activation("widgets", 1, 5),
        Err(SnapshotError::SchemaUpgradeMissing {
            from_epoch: 1,
            to_epoch: 5,
            ..
        })
    ));

    // Cycle / non-forward hop rejection.
    let mut bad_reg = SchemaRegistry::new();
    bad_reg.register_additive_zero("cyclic", 1, 2, Some(make_schema(2)), false);
    bad_reg.register_additive_zero("cyclic", 2, 1, Some(make_schema(1)), false);
    assert!(matches!(
        bad_reg.plan_activation("cyclic", 1, 3),
        Err(SnapshotError::SchemaUpgradeFailed { .. })
    ));
}

// ===========================================================================
// U8 Tests: Offline Zero-Copy Template Schema Upgrade
// ===========================================================================

#[test]
fn u8_offline_zero_copy_template_upgrade_multi_space_end_to_end() {
    let _h = test_host();
    let backing_store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let tracking = Arc::new(TrackingBlobStore::new(Arc::clone(&backing_store)));
    let store: Arc<dyn BlobStore> = tracking.clone();

    let q = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q));
    let plat = MockPlatform::new();
    let pool = Arc::new(ExtentPool::new());
    let mm = MmManager::new(
        &ts1,
        Arc::clone(&pool),
        Arc::clone(&plat),
        MmConfig::default(),
    )
    .unwrap();
    let thread = q.register();
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let clock_rebase = ClockRebase::new();

    // 1. Populate TWO distinct guest address spaces with distinct memory pages.
    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    let va1 = 0x0010_0000u64;
    let va2 = 0x0020_0000u64;
    mm.mmap_anonymous(
        &thread,
        as1,
        va1,
        3 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.mmap_anonymous(
        &thread,
        as2,
        va2,
        2 * PAGE_SIZE_U64,
        rw_prot(),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    let page_as1_0 = vec![0xA1u8; PAGE_SIZE];
    let page_as1_2 = vec![0xA3u8; PAGE_SIZE];
    let page_as2_1 = vec![0xB2u8; PAGE_SIZE];
    mm.copy_out(as1, va1, &page_as1_0).unwrap();
    mm.copy_out(as1, va1 + 2 * PAGE_SIZE_U64, &page_as1_2)
        .unwrap();
    mm.copy_out(as2, va2 + PAGE_SIZE_U64, &page_as2_1).unwrap();

    // 2. Populate a v1 columnar table (`widgets`, schema_version = 1).
    let table_v1 = ts1.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let lock_v1 = table_v1
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v1 = table_v1
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v1.domain())
        .unwrap();

    let expected_rows = [(10u64, 100u64), (20u64, 200u64), (30u64, 300u64)];
    for &(id, value) in &expected_rows {
        let mut draft = table_v1.alloc_draft(&thread).unwrap();
        col_widget_v1.init(&mut draft, WidgetRowV1 { id, value });
        let _ = draft.publish();
    }

    // 3. Capture durable template snapshot at schema_epoch = 1, min_build = 2.
    let mut lineage = SnapshotLineage::new();
    let committed = {
        let tsrc = TableSource::new("widgets", &table_v1);
        let cap_in = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: Some(&clock_rebase),
            mm: Some(&mm),
            address_spaces: &[(1, as1), (2, as2)],
            file_contents: &[],
            tables: &[&tsrc],
            secrets_provider: None,
        };
        let mut opts = CaptureOptions::durable_full(JobId::new(1, 100), HostArch::Arm64);
        opts.schema_epoch = 1;
        opts.min_build = 2;
        opts.parts = SnapshotParts::FS_AND_MEMORY;
        SnapshotEngine::capture_snapshot(&cap_in, &store, opts, &mut lineage, |_| {}).unwrap()
    };

    let v1_manifest_id = committed.manifest_id;
    let v1_manifest = SnapshotManifest::load(store.as_ref(), &v1_manifest_id).unwrap();
    assert_eq!(v1_manifest.schema_epoch, 1);
    assert_eq!(v1_manifest.min_build, 2);
    assert_eq!(v1_manifest.memory_spaces.len(), 2);
    let mem_tree_root = v1_manifest.memory_tree_root.expect("memory_tree_root");
    let mem_data_blobs = collect_memory_data_blobs(store.as_ref(), mem_tree_root);
    assert!(
        !mem_data_blobs.is_empty(),
        "captured multi-space snapshot must have populated memory data blobs"
    );

    // Build v2 and v3 schemas for registration.
    let ts2 = TableSet::new(Arc::clone(&q));
    let table_v2_schema_builder = ts2.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        2,
    );
    let lock_v2 = table_v2_schema_builder
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let _ = table_v2_schema_builder
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v2.domain())
        .unwrap();
    let _ = table_v2_schema_builder
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v2.domain())
        .unwrap();
    let v2_schema = table_v2_schema_builder.schema_descriptor();

    let ts3 = TableSet::new(Arc::clone(&q));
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
    let col_extra_v2_v3 = table_v3
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v3.domain())
        .unwrap();
    let col_extra_v3_v3 = table_v3
        .add_named_guarded_column::<WidgetExtraV3>(ColumnSpec::new("extra_v3"), lock_v3.domain())
        .unwrap();
    let v3_schema = table_v3.schema_descriptor();

    let mut registry = SchemaRegistry::new();
    registry.register_multi_hop_step(
        "widgets",
        1,
        2,
        Some(v2_schema),
        Box::new(WidgetV1ToV2Upgrade),
    );
    registry.register_multi_hop_step(
        "widgets",
        2,
        3,
        Some(v3_schema),
        Box::new(WidgetV2ToV3Upgrade),
    );
    registry
        .register_activation("widgets", "extra_v2", 2, SchemaPhase::Added)
        .unwrap();
    registry
        .register_activation("widgets", "extra_v2", 3, SchemaPhase::Switched)
        .unwrap();
    registry
        .register_activation("widgets", "extra_v3", 3, SchemaPhase::Added)
        .unwrap();

    // 4. Run offline zero-copy template upgrade: epoch 1 -> 3, min_build = 5.
    tracking.reset_counts();
    let res = upgrade_template_snapshot(
        store.as_ref(),
        v1_manifest_id,
        &registry,
        TemplateUpgradeOptions::new(3, 5),
    )
    .unwrap();

    assert!(res.upgraded);
    assert_ne!(res.manifest_digest, v1_manifest_id);
    assert_eq!(res.source_schema_epoch, 1);
    assert_eq!(res.target_schema_epoch, 3);
    assert_eq!(res.min_build, 5);
    assert_eq!(res.steps_applied, 2);
    assert!(res.memory_blobs_reused > 0);
    assert!(res.table_blobs_written > 0);
    assert_eq!(
        res.audit.all_active_features(),
        vec![("widgets", "extra_v2")]
    );
    assert_eq!(
        res.audit.all_dual_write_features(),
        vec![("widgets", "extra_v3")]
    );

    // Prove ZERO guest memory data blobs were read OR rewritten!
    let puts = tracking.puts();
    let data_reads = tracking.data_reads();
    for mem_blob in &mem_data_blobs {
        assert!(
            !puts.contains(mem_blob),
            "memory data blob {mem_blob:?} MUST NOT be rewritten during offline template upgrade"
        );
        assert!(
            !data_reads.contains(mem_blob),
            "memory data blob {mem_blob:?} MUST NOT be read during offline template upgrade"
        );
    }
    assert!(
        !puts.contains(&mem_tree_root),
        "extent-tree root MUST NOT be rewritten during offline template upgrade"
    );

    // Verify GC reachability in the upgraded manifest's IndexEnvelope::refs!
    let upgraded_env = store.get_index(&res.manifest_digest).unwrap();
    let upgraded_manifest = SnapshotManifest::from_envelope(&upgraded_env).unwrap();
    assert_eq!(upgraded_manifest.schema_epoch, 3);
    assert_eq!(upgraded_manifest.min_build, 5);
    assert_eq!(upgraded_manifest.memory_tree_root, Some(mem_tree_root));
    assert_eq!(upgraded_manifest.memory_spaces, v1_manifest.memory_spaces);
    assert_eq!(upgraded_manifest.file_contents, v1_manifest.file_contents);
    assert_eq!(upgraded_manifest.saved_clocks, v1_manifest.saved_clocks);
    assert_eq!(upgraded_manifest.arch, v1_manifest.arch);
    assert_eq!(upgraded_manifest.job_id, v1_manifest.job_id);
    assert_eq!(upgraded_manifest.family_id, v1_manifest.family_id);
    assert_eq!(upgraded_manifest.mode, SnapshotMode::Full);
    assert!(
        upgraded_env.refs.contains(&mem_tree_root),
        "upgraded manifest IndexEnvelope::refs MUST pin reused memory_tree_root for GC"
    );
    let upgraded_table_ref = upgraded_manifest.table_entry("widgets").unwrap();
    assert_eq!(upgraded_table_ref.schema_version, 3);
    assert!(
        upgraded_env.refs.contains(&upgraded_table_ref.image_blob),
        "upgraded manifest IndexEnvelope::refs MUST pin new TableImageIndex blob for GC"
    );

    // 5. Idempotency: running upgrade_template_snapshot a second time is a zero-write no-op!
    tracking.reset_counts();
    let second = upgrade_template_snapshot(
        store.as_ref(),
        res.manifest_digest,
        &registry,
        TemplateUpgradeOptions::new(3, 5),
    )
    .unwrap();
    assert!(!second.upgraded);
    assert_eq!(second.manifest_digest, res.manifest_digest);
    assert_eq!(second.steps_applied, 0);
    assert_eq!(second.table_blobs_written, 0);
    assert_eq!(second.memory_blobs_reused, res.memory_blobs_reused);
    assert!(
        tracking.puts().is_empty(),
        "idempotent no-op template upgrade MUST issue zero BlobStore puts"
    );

    // 6. Error paths: downgrade and missing step fail cleanly with ZERO writes!
    tracking.reset_counts();
    assert!(matches!(
        upgrade_template_snapshot(
            store.as_ref(),
            res.manifest_digest,
            &registry,
            TemplateUpgradeOptions::new(2, 5),
        ),
        Err(SnapshotError::SchemaUpgradeFailed {
            from_epoch: 3,
            to_epoch: 2,
            ..
        })
    ));
    assert!(tracking.puts().is_empty());

    assert!(matches!(
        upgrade_template_snapshot(
            store.as_ref(),
            res.manifest_digest,
            &registry,
            TemplateUpgradeOptions::new(4, 6),
        ),
        Err(SnapshotError::SchemaUpgradeMissing {
            from_epoch: 3,
            to_epoch: 4,
            ..
        })
    ));
    assert!(tracking.puts().is_empty());

    // 7. Restore from upgraded template with an EMPTY SchemaRegistry (0 runtime upgrades)!
    let mm_restore = MmManager::new(
        &ts3,
        Arc::clone(&pool),
        Arc::clone(&plat),
        MmConfig::default(),
    )
    .unwrap();
    let empty_registry = SchemaRegistry::new();
    let restored = {
        let mut tgt = TableTarget::new("widgets", &mut table_v3);
        let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
        let mut restore_in = RestoreInput {
            schema_registry: &empty_registry,
            clock_rebase: &clock_rebase,
            tasks: Some(&tasks),
            mm: Some(&mm_restore),
            thread: Some(&thread),
            deferred: None,
            tables: &mut targets,
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        SnapshotEngine::restore_snapshot(
            &store,
            &res.manifest_digest,
            RestoreOptions::clone_sandbox(5, JobId::new(2, 200), None),
            &mut restore_in,
        )
        .unwrap()
    };

    // Verify upgraded v3 table rows.
    let mut restored_rows = Vec::new();
    table_v3.for_each_live(|h| {
        let rg = lock_v3.read(&table_v3, h).unwrap();
        let w = *rg.read(&col_widget_v3);
        let e2 = *rg.read(&col_extra_v2_v3);
        let e3 = *rg.read(&col_extra_v3_v3);
        restored_rows.push((w.id, w.value, e2.scaled, e3.tag));
    });
    restored_rows.sort_by_key(|r| r.0);
    assert_eq!(
        restored_rows,
        vec![
            (10, 100, 307, 10_307),
            (20, 200, 607, 10_607),
            (30, 300, 907, 10_907),
        ]
    );

    // Verify both restored AddressSpaces read back exact original guest memory bytes.
    assert_eq!(restored.restored_spaces.len(), 2);
    let r_as1 = restored.restored_spaces[0].1;
    let r_as2 = restored.restored_spaces[1].1;
    let mut buf = vec![0u8; PAGE_SIZE];
    mm_restore.copy_in(r_as1, va1, &mut buf).unwrap();
    assert_eq!(buf, page_as1_0);
    mm_restore
        .copy_in(r_as1, va1 + 2 * PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(buf, page_as1_2);
    mm_restore
        .copy_in(r_as2, va2 + PAGE_SIZE_U64, &mut buf)
        .unwrap();
    assert_eq!(buf, page_as2_1);

    // Clean up restored and original spaces/files.
    for (_, sp) in &restored.restored_spaces {
        mm_restore.destroy_address_space(&thread, *sp).unwrap();
    }
    for fc in &restored.lazy_backing_files {
        mm_restore.destroy_file_content(&thread, *fc).unwrap();
    }
    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
}

#[test]
fn u8_offline_template_upgrade_folds_delta_layers_on_local_dir_store() {
    let _h = test_host();
    let tmp = TempDirGuard::new("delta-upgrade");
    let dir_store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&tmp.path).unwrap());
    let tracking = Arc::new(TrackingBlobStore::new(Arc::clone(&dir_store)));
    let store: Arc<dyn BlobStore> = tracking.clone();

    let q = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q));
    let thread = q.register();
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let clock_rebase = ClockRebase::new();

    // Create v1 table and take a Full snapshot, then mutate and take a Delta snapshot.
    let table_v1 = ts1.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let lock_v1 = table_v1
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v1 = table_v1
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v1.domain())
        .unwrap();

    let mut d1 = table_v1.alloc_draft(&thread).unwrap();
    col_widget_v1.init(&mut d1, WidgetRowV1 { id: 1, value: 10 });
    let h1 = d1.publish();

    let mut lineage = SnapshotLineage::new();
    {
        let tsrc = TableSource::new("widgets", &table_v1);
        let cap_in: CaptureInput<'_, MockPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: Some(&clock_rebase),
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &[&tsrc],
            secrets_provider: None,
        };
        let mut opts =
            CaptureOptions::filesystem_only(JobId::new(3, 1), HostArch::Arm64, SnapshotMode::Full);
        opts.schema_epoch = 1;
        opts.min_build = 1;
        let _ =
            SnapshotEngine::capture_snapshot(&cap_in, &store, opts, &mut lineage, |_| {}).unwrap();
    }

    // Mutate existing row AND insert a second row, then take an incremental Delta snapshot.
    {
        let mut wg = lock_v1.write(&table_v1, h1).unwrap();
        *wg.write(&col_widget_v1) = WidgetRowV1 { id: 1, value: 50 };
    }
    let mut d2 = table_v1.alloc_draft(&thread).unwrap();
    col_widget_v1.init(&mut d2, WidgetRowV1 { id: 2, value: 75 });
    let _h2 = d2.publish();

    let delta_committed = {
        let tsrc = TableSource::new("widgets", &table_v1);
        let cap_in: CaptureInput<'_, MockPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: Some(&clock_rebase),
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &[&tsrc],
            secrets_provider: None,
        };
        let mut opts =
            CaptureOptions::filesystem_only(JobId::new(3, 1), HostArch::Arm64, SnapshotMode::Delta);
        opts.schema_epoch = 1;
        opts.min_build = 1;
        SnapshotEngine::capture_snapshot(&cap_in, &store, opts, &mut lineage, |_| {}).unwrap()
    };

    // Upgrade delta template from v1 -> v2 on LocalDirStore.
    let ts2 = TableSet::new(Arc::clone(&q));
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
    let col_w2 = table_v2
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v2.domain())
        .unwrap();
    let col_e2 = table_v2
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v2.domain())
        .unwrap();
    let v2_schema = table_v2.schema_descriptor();

    let mut reg = SchemaRegistry::new();
    reg.register_multi_hop_step("widgets", 1, 2, None, Box::new(WidgetV1ToV2Upgrade));

    let upgraded = upgrade_template_snapshot(
        store.as_ref(),
        delta_committed.manifest_id,
        &reg,
        TemplateUpgradeOptions::new(2, 2).with_target_schema("widgets", v2_schema),
    )
    .unwrap();
    assert!(upgraded.upgraded);
    assert_eq!(upgraded.steps_applied, 1);

    // Restore directly into table_v2 with an empty registry and verify delta mutations survived!
    let empty_reg = SchemaRegistry::new();
    let mut tgt = TableTarget::new("widgets", &mut table_v2);
    let mut targets: [&mut dyn rvisor_warden_snapshot::SnapshotTableTarget; 1] = [&mut tgt];
    let mut restore_in: RestoreInput<'_, MockPlatform> = RestoreInput {
        schema_registry: &empty_reg,
        clock_rebase: &clock_rebase,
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
        &upgraded.manifest_digest,
        RestoreOptions::resume(2),
        &mut restore_in,
    )
    .unwrap();

    let mut rows = Vec::new();
    table_v2.for_each_live(|h| {
        let rg = lock_v2.read(&table_v2, h).unwrap();
        let w = *rg.read(&col_w2);
        let e = *rg.read(&col_e2);
        rows.push((w.id, w.value, e.scaled));
    });
    rows.sort_by_key(|r| r.0);
    assert_eq!(rows, vec![(1, 50, 157), (2, 75, 232)]);
}

// ===========================================================================
// Regression Tests: Metadata Verification, Malformed Schemas, Malformed Deltas
// ===========================================================================

fn recompute_rvtb_digest(bytes: &mut [u8]) {
    const DIGEST_FIELD_OFFSET: usize = 20;
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET_BASIS;
    let digest_end = DIGEST_FIELD_OFFSET + 8;
    for &b in &bytes[..DIGEST_FIELD_OFFSET] {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    for _ in 0..8 {
        h = h.wrapping_mul(PRIME);
    }
    for &b in &bytes[digest_end..] {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    let digest = if h == 0 { 1 } else { h };
    bytes[DIGEST_FIELD_OFFSET..digest_end].copy_from_slice(&digest.to_le_bytes());
}

fn capture_v1_widget_snapshot(
    store: &Arc<dyn BlobStore>,
    q: &Arc<QuiescenceDomain>,
) -> (BlobId, TableSchemaDescriptor) {
    let ts1 = TableSet::new(Arc::clone(q));
    let thread = q.register();
    let tasks = TaskTables::new(Arc::clone(q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let clock_rebase = ClockRebase::new();

    let table_v1 = ts1.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let lock_v1 = table_v1
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v1 = table_v1
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v1.domain())
        .unwrap();

    let mut d = table_v1.alloc_draft(&thread).unwrap();
    col_widget_v1.init(&mut d, WidgetRowV1 { id: 7, value: 42 });
    let _ = d.publish();

    let mut lineage = SnapshotLineage::new();
    let tsrc = TableSource::new("widgets", &table_v1);
    let cap_in: CaptureInput<'_, MockPlatform> = CaptureInput {
        tasks: &tasks,
        stw: &stw,
        quiescence: q,
        clock_rebase: Some(&clock_rebase),
        mm: None,
        address_spaces: &[],
        file_contents: &[],
        tables: &[&tsrc],
        secrets_provider: None,
    };
    let mut opts =
        CaptureOptions::filesystem_only(JobId::new(9, 1), HostArch::Arm64, SnapshotMode::Full);
    opts.schema_epoch = 1;
    opts.min_build = 1;
    let committed =
        SnapshotEngine::capture_snapshot(&cap_in, store, opts, &mut lineage, |_| {}).unwrap();

    // Build canonical v2 schema descriptor.
    let ts2 = TableSet::new(Arc::clone(q));
    let table_v2 = ts2.create_table_with_schema_version::<Task>(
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
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v2.domain())
        .unwrap();
    (committed.manifest_id, table_v2.schema_descriptor())
}

#[test]
fn u8_rejects_mismatched_table_image_index_and_rvtb_metadata() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let q = QuiescenceDomain::new();
    let (v1_manifest_id, v2_schema) = capture_v1_widget_snapshot(&store, &q);

    let mut reg = SchemaRegistry::new();
    reg.register_multi_hop_step(
        "widgets",
        1,
        2,
        Some(v2_schema),
        Box::new(WidgetV1ToV2Upgrade),
    );

    let orig_manifest = SnapshotManifest::load(store.as_ref(), &v1_manifest_id).unwrap();
    let orig_entry = orig_manifest.table_entry("widgets").unwrap().clone();
    let orig_idx = TableImageIndex::load_from(store.as_ref(), &orig_entry.image_blob).unwrap();

    // Case 1: TableImageIndex metadata disagrees with manifest TableImageRef
    // (mismatched table_name, kind_id, schema_version, and schema_digest).
    for mutate_idx in [
        (|idx: &mut TableImageIndex| idx.table_name = "other_table".into())
            as fn(&mut TableImageIndex),
        |idx| idx.kind_id = idx.kind_id.wrapping_add(1),
        |idx| idx.schema_version = idx.schema_version.wrapping_add(1),
        |idx| idx.schema_digest ^= 0xDEAD_BEEF,
    ] {
        let mut bad_idx = orig_idx.clone();
        mutate_idx(&mut bad_idx);
        let (bad_idx_id, _) = bad_idx.store_to(store.as_ref()).unwrap();

        let mut bad_manifest = orig_manifest.clone();
        bad_manifest.table_entries[0].image_blob = bad_idx_id;
        let (bad_manifest_id, _) = bad_manifest.commit(store.as_ref()).unwrap();

        let err = upgrade_template_snapshot(
            store.as_ref(),
            bad_manifest_id,
            &reg,
            TemplateUpgradeOptions::new(2, 1),
        )
        .expect_err("mismatched TableImageIndex metadata must be rejected");
        assert!(
            matches!(err, SnapshotError::InvalidManifest(_)),
            "expected InvalidManifest, got {err:?}"
        );
    }

    // Case 2: TableImageIndex matches TableImageRef, but underlying RVTB0001
    // image disagrees on schema_digest or kind_id.
    {
        let mut spoofed_idx = orig_idx.clone();
        spoofed_idx.schema_digest ^= 0x1234_5678;
        let (spoofed_idx_id, _) = spoofed_idx.store_to(store.as_ref()).unwrap();

        let mut spoofed_manifest = orig_manifest.clone();
        spoofed_manifest.table_entries[0].schema_digest = spoofed_idx.schema_digest;
        spoofed_manifest.table_entries[0].image_blob = spoofed_idx_id;
        let (spoofed_manifest_id, _) = spoofed_manifest.commit(store.as_ref()).unwrap();

        let err = upgrade_template_snapshot(
            store.as_ref(),
            spoofed_manifest_id,
            &reg,
            TemplateUpgradeOptions::new(2, 1),
        )
        .expect_err("RVTB0001 schema_digest mismatch must be rejected");
        assert!(
            matches!(err, SnapshotError::SchemaUpgradeFailed { .. }),
            "expected SchemaUpgradeFailed, got {err:?}"
        );
    }

    {
        let mut spoofed_idx = orig_idx.clone();
        spoofed_idx.kind_id = spoofed_idx.kind_id.wrapping_add(7);
        let (spoofed_idx_id, _) = spoofed_idx.store_to(store.as_ref()).unwrap();

        let mut spoofed_manifest = orig_manifest.clone();
        spoofed_manifest.table_entries[0].kind_id = spoofed_idx.kind_id;
        spoofed_manifest.table_entries[0].image_blob = spoofed_idx_id;
        let (spoofed_manifest_id, _) = spoofed_manifest.commit(store.as_ref()).unwrap();

        let err = upgrade_template_snapshot(
            store.as_ref(),
            spoofed_manifest_id,
            &reg,
            TemplateUpgradeOptions::new(2, 1),
        )
        .expect_err("RVTB0001 kind_id mismatch must be rejected");
        assert!(
            matches!(err, SnapshotError::SchemaUpgradeFailed { .. }),
            "expected SchemaUpgradeFailed, got {err:?}"
        );
    }
}

#[test]
fn u8_rejects_malformed_target_schema_without_panicking() {
    let _h = test_host();
    let backing_store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let tracking = Arc::new(TrackingBlobStore::new(Arc::clone(&backing_store)));
    let store: Arc<dyn BlobStore> = tracking.clone();
    let q = QuiescenceDomain::new();
    let (v1_manifest_id, v2_schema) = capture_v1_widget_snapshot(&store, &q);

    let mut reg = SchemaRegistry::new();
    reg.register_multi_hop_step("widgets", 1, 2, None, Box::new(WidgetV1ToV2Upgrade));

    let bad_schemas: Vec<(&str, TableSchemaDescriptor)> = vec![
        ("elem_stride == 0", {
            let mut s = v2_schema.clone();
            s.columns[1].elem_stride = 0;
            s
        }),
        ("elem_size > elem_stride", {
            let mut s = v2_schema.clone();
            s.columns[1].elem_size = s.columns[1].elem_stride + 8;
            s
        }),
        ("!persisted", {
            let mut s = v2_schema.clone();
            s.columns[1].persisted = false;
            s
        }),
        ("lock column kind", {
            let mut s = v2_schema.clone();
            s.columns[1].kind = ColumnKind::LockPadded;
            s
        }),
        ("stride overflow", {
            let mut s = v2_schema.clone();
            s.columns[1].elem_stride = u32::MAX;
            s
        }),
        ("oversized column name", {
            let mut s = v2_schema.clone();
            s.columns[1].name = "x".repeat(usize::from(u16::MAX) + 1);
            s
        }),
    ];

    for (label, bad_schema) in bad_schemas {
        tracking.reset_counts();
        let err = upgrade_template_snapshot(
            store.as_ref(),
            v1_manifest_id,
            &reg,
            TemplateUpgradeOptions::new(2, 1).with_target_schema("widgets", bad_schema),
        )
        .expect_err("malformed target_schema must be rejected");
        assert!(
            matches!(err, SnapshotError::SchemaUpgradeFailed { .. }),
            "case `{label}` expected SchemaUpgradeFailed, got {err:?}"
        );
        assert!(
            tracking.puts().is_empty(),
            "case `{label}` must not write any blobs on rejection"
        );
    }
}

#[test]
fn u8_rejects_malformed_dirty_delta_without_panicking_or_allocating() {
    let _h = test_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let q = QuiescenceDomain::new();
    let ts1 = TableSet::new(Arc::clone(&q));
    let thread = q.register();
    let tasks = TaskTables::new(Arc::clone(&q)).unwrap();
    let stw = StopTheWorldCoordinator::new();
    let clock_rebase = ClockRebase::new();

    let table_v1 = ts1.create_table_with_schema_version::<Task>(
        TableConfig {
            chunk_shift: 4,
            ..TableConfig::small()
        },
        1,
    );
    let lock_v1 = table_v1
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let col_widget_v1 = table_v1
        .add_named_guarded_column::<WidgetRowV1>(ColumnSpec::new("widget"), lock_v1.domain())
        .unwrap();

    let mut d1 = table_v1.alloc_draft(&thread).unwrap();
    col_widget_v1.init(&mut d1, WidgetRowV1 { id: 1, value: 10 });
    let h1 = d1.publish();

    let mut lineage = SnapshotLineage::new();
    let base_committed = {
        let tsrc = TableSource::new("widgets", &table_v1);
        let cap_in: CaptureInput<'_, MockPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: Some(&clock_rebase),
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &[&tsrc],
            secrets_provider: None,
        };
        let mut opts =
            CaptureOptions::filesystem_only(JobId::new(10, 1), HostArch::Arm64, SnapshotMode::Full);
        opts.schema_epoch = 1;
        opts.min_build = 1;
        SnapshotEngine::capture_snapshot(&cap_in, &store, opts, &mut lineage, |_| {}).unwrap()
    };

    // Mutate and capture a valid DirtyDelta snapshot.
    {
        let mut wg = lock_v1.write(&table_v1, h1).unwrap();
        *wg.write(&col_widget_v1) = WidgetRowV1 { id: 1, value: 99 };
    }
    let delta_committed = {
        let tsrc = TableSource::new("widgets", &table_v1);
        let cap_in: CaptureInput<'_, MockPlatform> = CaptureInput {
            tasks: &tasks,
            stw: &stw,
            quiescence: &q,
            clock_rebase: Some(&clock_rebase),
            mm: None,
            address_spaces: &[],
            file_contents: &[],
            tables: &[&tsrc],
            secrets_provider: None,
        };
        let mut opts = CaptureOptions::filesystem_only(
            JobId::new(10, 1),
            HostArch::Arm64,
            SnapshotMode::Delta,
        );
        opts.schema_epoch = 1;
        opts.min_build = 1;
        SnapshotEngine::capture_snapshot(&cap_in, &store, opts, &mut lineage, |_| {}).unwrap()
    };

    let base_manifest =
        SnapshotManifest::load(store.as_ref(), &base_committed.manifest_id).unwrap();
    let base_idx =
        TableImageIndex::load_from(store.as_ref(), &base_manifest.table_entries[0].image_blob)
            .unwrap();

    let delta_manifest =
        SnapshotManifest::load(store.as_ref(), &delta_committed.manifest_id).unwrap();
    let delta_idx =
        TableImageIndex::load_from(store.as_ref(), &delta_manifest.table_entries[0].image_blob)
            .unwrap();
    let valid_delta = delta_idx
        .load_delta_layers(store.as_ref())
        .unwrap()
        .remove(0);
    let delta_info = inspect_snapshot(&valid_delta).unwrap();
    let meta_len = delta_info.metadata_len as usize;

    // Build v2 schema and registry.
    let ts2 = TableSet::new(Arc::clone(&q));
    let table_v2 = ts2.create_table_with_schema_version::<Task>(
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
        .add_named_guarded_column::<WidgetExtraV2>(ColumnSpec::new("extra_v2"), lock_v2.domain())
        .unwrap();
    let v2_schema = table_v2.schema_descriptor();

    let mut reg = SchemaRegistry::new();
    reg.register_multi_hop_step(
        "widgets",
        1,
        2,
        Some(v2_schema),
        Box::new(WidgetV1ToV2Upgrade),
    );

    let commit_tampered_delta = |tampered_delta: &[u8]| -> BlobId {
        let (_, new_idx_id, _, _) = base_idx
            .append_delta(store.as_ref(), DEFAULT_BLOB_CAP, tampered_delta)
            .unwrap();
        let mut m = delta_manifest.clone();
        m.table_entries[0].image_blob = new_idx_id;
        let (mid, _) = m.commit(store.as_ref()).unwrap();
        mid
    };

    // Case 1: Delta chunk record referencing a non-Present chunk_idx (out-of-bounds / Absent).
    {
        let mut bad = valid_delta[..meta_len].to_vec();
        bad.extend_from_slice(&1u32.to_le_bytes()); // chunk_record_count = 1
        bad.extend_from_slice(&999u32.to_le_bytes()); // non-Present chunk_idx
        bad.push(1u8); // ReplaceZeroed
        bad.extend_from_slice(&0u32.to_le_bytes()); // hdr_page_count = 0
        bad.extend_from_slice(&0u32.to_le_bytes()); // col_delta_count = 0
        recompute_rvtb_digest(&mut bad);

        let mid = commit_tampered_delta(&bad);
        let err =
            upgrade_template_snapshot(store.as_ref(), mid, &reg, TemplateUpgradeOptions::new(2, 1))
                .expect_err("non-Present delta chunk record must be rejected");
        assert!(
            matches!(err, SnapshotError::Persist(PersistError::CorruptImage(_))),
            "expected Persist(CorruptImage), got {err:?}"
        );
    }

    // Case 2: Delta header page with unaligned page_offset.
    {
        let mut bad = valid_delta[..meta_len].to_vec();
        bad.extend_from_slice(&1u32.to_le_bytes()); // chunk_record_count = 1
        bad.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx = 0 (Present)
        bad.push(0u8); // OverlayExisting
        bad.extend_from_slice(&1u32.to_le_bytes()); // hdr_page_count = 1
        bad.extend_from_slice(&123u32.to_le_bytes()); // unaligned page_offset
        bad.extend_from_slice(&(SNAPSHOT_PAGE_SIZE as u32).to_le_bytes());
        bad.extend_from_slice(&vec![0u8; SNAPSHOT_PAGE_SIZE]);
        bad.extend_from_slice(&0u32.to_le_bytes()); // col_delta_count = 0
        recompute_rvtb_digest(&mut bad);

        let mid = commit_tampered_delta(&bad);
        let err =
            upgrade_template_snapshot(store.as_ref(), mid, &reg, TemplateUpgradeOptions::new(2, 1))
                .expect_err("unaligned delta page_offset must be rejected");
        assert!(
            matches!(err, SnapshotError::Persist(PersistError::CorruptImage(_))),
            "expected Persist(CorruptImage), got {err:?}"
        );
    }

    // Case 3: Delta column page with byte_len != SNAPSHOT_PAGE_SIZE.
    {
        let mut bad = valid_delta[..meta_len].to_vec();
        bad.extend_from_slice(&1u32.to_le_bytes()); // chunk_record_count = 1
        bad.extend_from_slice(&0u32.to_le_bytes()); // chunk_idx = 0 (Present)
        bad.push(0u8); // OverlayExisting
        bad.extend_from_slice(&0u32.to_le_bytes()); // hdr_page_count = 0
        bad.extend_from_slice(&1u32.to_le_bytes()); // col_delta_count = 1
        bad.extend_from_slice(&0u32.to_le_bytes()); // col_idx = 0
        bad.extend_from_slice(&1u32.to_le_bytes()); // page_count = 1
        bad.extend_from_slice(&0u32.to_le_bytes()); // page_offset = 0
        bad.extend_from_slice(&512u32.to_le_bytes()); // bad byte_len != SNAPSHOT_PAGE_SIZE
        bad.extend_from_slice(&vec![0u8; 512]);
        recompute_rvtb_digest(&mut bad);

        let mid = commit_tampered_delta(&bad);
        let err =
            upgrade_template_snapshot(store.as_ref(), mid, &reg, TemplateUpgradeOptions::new(2, 1))
                .expect_err("bad delta byte_len must be rejected");
        assert!(
            matches!(err, SnapshotError::Persist(PersistError::CorruptImage(_))),
            "expected Persist(CorruptImage), got {err:?}"
        );
    }

    // Case 4: Delta with mismatched page_size (preamble bytes [12..16]).
    {
        let mut bad = valid_delta.clone();
        let bad_page_size = delta_info.page_size * 2;
        bad[12..16].copy_from_slice(&bad_page_size.to_le_bytes());
        recompute_rvtb_digest(&mut bad);

        let mid = commit_tampered_delta(&bad);
        let err =
            upgrade_template_snapshot(store.as_ref(), mid, &reg, TemplateUpgradeOptions::new(2, 1))
                .expect_err("mismatched delta page_size must be rejected");
        assert!(
            matches!(err, SnapshotError::Persist(PersistError::CorruptImage(_))),
            "expected Persist(CorruptImage), got {err:?}"
        );
    }

    // Case 5: Delta with out-of-bounds metadata_len (preamble bytes [36..40]).
    {
        let mut bad = valid_delta.clone();
        bad[36..40].copy_from_slice(&16u32.to_le_bytes()); // < SNAPSHOT_PREAMBLE_LEN
        recompute_rvtb_digest(&mut bad);

        let mid = commit_tampered_delta(&bad);
        let err =
            upgrade_template_snapshot(store.as_ref(), mid, &reg, TemplateUpgradeOptions::new(2, 1))
                .expect_err("out-of-bounds delta metadata_len must be rejected");
        assert!(
            matches!(err, SnapshotError::Persist(PersistError::CorruptImage(_))),
            "expected Persist(CorruptImage), got {err:?}"
        );
    }
}
