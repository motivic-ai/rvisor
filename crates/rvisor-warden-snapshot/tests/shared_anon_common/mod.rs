#![forbid(unsafe_code)]
#![allow(dead_code)]

//! Shared test host, mock platform, sandbox harness, and store helpers for shared-anon snapshot tests.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{
    DirtyFrames, Exit, ExtentRun, GuestRange, Host, HostError, HostRegion, MapSource, Platform,
    PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MappingFlags, MappingKind, MmConfig, MmManager};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, TableSet};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    CaptureInput, CaptureOptions, CommittedSnapshot, ExtentTreeConfig, ExtentTreeWriter,
    FileContentDesc, HostResourceRebuilder, MemorySpaceDesc, RebuildContext, RestoreInput,
    RestoreOptions, RestoreResult, SavedClocks, SchemaRegistry, SnapshotEngine, SnapshotError,
    SnapshotLineage, SnapshotManifest, SnapshotMode, SnapshotParts,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

pub const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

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

struct SharedAnonTestHost {
    next_region_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, HostRegionState>>,
    rng_counter: AtomicU64,
    start: Instant,
}

impl SharedAnonTestHost {
    pub fn new() -> Self {
        Self {
            next_region_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            rng_counter: AtomicU64::new(0x1111_2222_3333_4444),
            start: Instant::now(),
        }
    }
}

impl Host for SharedAnonTestHost {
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
        1_000_000_000_000u64
            .saturating_add(self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_760_000_000_000_000_000u64
            .saturating_add(self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64)
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

static TEST_HOST: OnceLock<SharedAnonTestHost> = OnceLock::new();

pub fn ensure_host() {
    let h = TEST_HOST.get_or_init(SharedAnonTestHost::new);
    let _ = init_host(h);
}

pub fn read_host_extent_run(run: ExtentRun) -> Vec<u8> {
    let host = TEST_HOST.get().expect("host initialized");
    let regions = host.regions.lock().unwrap();
    let state = regions.get(&run.region).expect("pinned host region exists");
    let start_page = (run.offset as usize) / PAGE_SIZE;
    let page_count = (run.len as usize) / PAGE_SIZE;
    let mut out = Vec::with_capacity(run.len as usize);
    for p in start_page..start_page + page_count {
        out.extend_from_slice(&state.pages[p].snapshot_bytes());
    }
    out
}

pub fn assert_shared_anon_vma(
    mm: &MmManager<MockPlatform>,
    as_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    va: u64,
    len: u64,
) {
    let vmas = mm.list_vmas(as_h).expect("list_vmas");
    let vma = vmas
        .iter()
        .find(|v| v.start == va && v.end == va + len)
        .unwrap_or_else(|| panic!("missing VMA [{va:#x}..{:#x}) in {vmas:?}", va + len));
    assert_eq!(vma.kind, MappingKind::Anonymous);
    assert_eq!(
        vma.flags,
        MappingFlags::SHARED.union(MappingFlags::ANONYMOUS)
    );
    assert!(!vma.is_file_backed());
    assert!(!vma.file_content.is_valid());
}

pub struct MockPlatform {
    caps: PlatformCaps,
    layout: AddressSpaceLayout,
    next_space_id: AtomicU64,
    pub spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, Prot>>>>,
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
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

pub struct TestSandbox {
    pub quiescence: Arc<QuiescenceDomain>,
    pub pool: Arc<ExtentPool>,
    pub mm: MmManager<MockPlatform>,
    pub tasks: TaskTables,
    pub stw: StopTheWorldCoordinator,
    pub clocks: ClockRebase,
}

impl TestSandbox {
    pub fn new() -> Self {
        ensure_host();
        let quiescence = QuiescenceDomain::new();
        let table_set = TableSet::new(Arc::clone(&quiescence));
        let pool = Arc::new(ExtentPool::new());
        let platform = MockPlatform::new();
        let mm = MmManager::new(&table_set, Arc::clone(&pool), platform, MmConfig::default())
            .expect("MmManager::new");
        let tasks = TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables::new");
        let stw = StopTheWorldCoordinator::new();
        let clocks = ClockRebase::new();
        Self {
            quiescence,
            pool,
            mm,
            tasks,
            stw,
            clocks,
        }
    }
}

pub fn job(seq: u64) -> JobId {
    JobId::new(1, seq)
}

pub fn read_bytes(
    mm: &MmManager<MockPlatform>,
    as_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    va: u64,
    len: usize,
) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    mm.copy_in(as_h, va, &mut buf).expect("copy_in");
    buf
}

pub fn write_bytes(mm: &MmManager<MockPlatform>, as_h: Handle<AddressSpace>, va: u64, data: &[u8]) {
    mm.copy_out(as_h, va, data).expect("copy_out");
}

pub fn capture_spaces(
    sb: &TestSandbox,
    store: &Arc<dyn BlobStore>,
    spaces: &[(u64, Handle<AddressSpace>)],
    opts: CaptureOptions,
    lineage: &mut SnapshotLineage,
) -> CommittedSnapshot {
    let input = CaptureInput {
        quiescence: &sb.quiescence,
        stw: &sb.stw,
        tasks: &sb.tasks,
        clock_rebase: Some(&sb.clocks),
        mm: Some(&sb.mm),
        address_spaces: spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    SnapshotEngine::capture_snapshot(&input, store, opts, lineage, |_| {}).unwrap()
}

pub fn restore_sandbox(
    store: &Arc<dyn BlobStore>,
    manifest_id: &BlobId,
    opts: RestoreOptions,
) -> (TestSandbox, RegisteredThread, RestoreResult) {
    let dst = TestSandbox::new();
    let thread = dst.quiescence.register();
    let schema = SchemaRegistry::new();
    let mut r_in = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &dst.clocks,
        tasks: Some(&dst.tasks),
        mm: Some(&dst.mm),
        thread: Some(&thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res = SnapshotEngine::restore_snapshot(store, manifest_id, opts, &mut r_in).unwrap();
    (dst, thread, res)
}

pub fn teardown_sandbox(
    sb: TestSandbox,
    thread: &RegisteredThread,
    spaces: &[Handle<AddressSpace>],
    lazy_files: &[Handle<FileContent>],
) {
    for &as_h in spaces {
        sb.mm.destroy_address_space(thread, as_h).unwrap();
    }
    for &fc in lazy_files {
        sb.mm.destroy_file_content(thread, fc).unwrap();
    }
    drop(sb.mm);
    assert_eq!(sb.pool.live_frames(), 0);
}

pub struct FailingRebuilder;

impl HostResourceRebuilder for FailingRebuilder {
    fn name(&self) -> &str {
        "failing-rebuilder"
    }

    fn rebuild(&self, _ctx: &RebuildContext<'_>) -> Result<(), SnapshotError> {
        Err(SnapshotError::HookFailed {
            hook_name: "failing-rebuilder".into(),
            reason: "injected restore failure".into(),
        })
    }
}

pub fn commit_manifest_with_tree(
    store: &Arc<dyn BlobStore>,
    job_seq: u64,
    tree_root: BlobId,
    file_contents: Vec<FileContentDesc>,
    memory_spaces: Vec<MemorySpaceDesc>,
) -> BlobId {
    let manifest = SnapshotManifest {
        format_version: 3,
        schema_epoch: 1,
        min_build: 1,
        arch: HostArch::Arm64,
        job_id: job(job_seq),
        parts: SnapshotParts::MEMORY,
        mode: SnapshotMode::Full,
        durable: true,
        family_id: 1,
        parent_manifest: None,
        sandbox_epoch: 1,
        saved_clocks: SavedClocks::default(),
        table_entries: Vec::new(),
        memory_tree_root: Some(tree_root),
        memory_spaces,
        file_contents,
        fs_roots: Vec::new(),
        gpu_meta: None,
        transient_secrets: None,
        live_tasks: Vec::new(),
        guest_cpu: None,
        guestfs_state: None,
        volume_mounts: Vec::new(),
    };
    manifest.commit(store.as_ref()).unwrap().0
}

pub fn commit_manifest_with_memory(
    store: &Arc<dyn BlobStore>,
    job_seq: u64,
    file_contents: Vec<FileContentDesc>,
    memory_spaces: Vec<MemorySpaceDesc>,
) -> BlobId {
    let writer = ExtentTreeWriter::new(store.as_ref(), ExtentTreeConfig::default()).unwrap();
    let (tree_root, _) = writer.apply_updates(None, &[]).unwrap();
    commit_manifest_with_tree(store, job_seq, tree_root, file_contents, memory_spaces)
}

pub fn assert_restore_invalid_manifest_no_leaks(
    store: &Arc<dyn BlobStore>,
    manifest_id: &rvisor_blob::BlobId,
) {
    let dst = TestSandbox::new();
    let dst_thread = dst.quiescence.register();
    let schema = SchemaRegistry::new();
    let mut r_in = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &dst.clocks,
        tasks: Some(&dst.tasks),
        mm: Some(&dst.mm),
        thread: Some(&dst_thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let err =
        SnapshotEngine::restore_snapshot(store, manifest_id, RestoreOptions::resume(1), &mut r_in)
            .err()
            .expect("expected InvalidManifest restore error");
    assert!(
        matches!(err, SnapshotError::InvalidManifest(_)),
        "expected InvalidManifest, got {err:?}"
    );
    assert!(
        dst.mm.platform().spaces.read().unwrap().is_empty(),
        "rollback guard must destroy all restored address spaces on error"
    );
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0, "zero leaked frames on error");
}

pub struct CountingStore {
    inner: MemoryStore,
    pub put_calls: AtomicU64,
    pub put_bytes: AtomicU64,
    pub get_bytes: AtomicU64,
    pub get_range_calls: AtomicU64,
    pub get_range_bytes: AtomicU64,
    pub fail_put_on: AtomicU64,
    pub fail_get_range_on: AtomicU64,
    pub short_get_range_on: AtomicU64,
}

impl CountingStore {
    pub fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            put_calls: AtomicU64::new(0),
            put_bytes: AtomicU64::new(0),
            get_bytes: AtomicU64::new(0),
            get_range_calls: AtomicU64::new(0),
            get_range_bytes: AtomicU64::new(0),
            fail_put_on: AtomicU64::new(0),
            fail_get_range_on: AtomicU64::new(0),
            short_get_range_on: AtomicU64::new(0),
        }
    }

    pub fn reset_counts(&self) {
        self.put_calls.store(0, Ordering::Relaxed);
        self.put_bytes.store(0, Ordering::Relaxed);
        self.get_bytes.store(0, Ordering::Relaxed);
        self.get_range_calls.store(0, Ordering::Relaxed);
        self.get_range_bytes.store(0, Ordering::Relaxed);
        self.fail_put_on.store(0, Ordering::Relaxed);
        self.fail_get_range_on.store(0, Ordering::Relaxed);
        self.short_get_range_on.store(0, Ordering::Relaxed);
    }

    pub fn bytes_read(&self) -> u64 {
        self.get_bytes.load(Ordering::Relaxed) + self.get_range_bytes.load(Ordering::Relaxed)
    }

    pub fn bytes_written(&self) -> u64 {
        self.put_bytes.load(Ordering::Relaxed)
    }
}

impl BlobStore for CountingStore {
    fn put(
        &self,
        id: &rvisor_blob::BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        let call = self.put_calls.fetch_add(1, Ordering::Relaxed) + 1;
        if self.fail_put_on.load(Ordering::Relaxed) == call {
            return Err(rvisor_blob::BlobError::NotFound(*id));
        }
        let meta = self.inner.put(id, data)?;
        self.put_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(meta)
    }

    fn get(&self, id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        let out = self.inner.get(id)?;
        self.get_bytes
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        Ok(out)
    }

    fn get_range(
        &self,
        id: &rvisor_blob::BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        let call = self.get_range_calls.fetch_add(1, Ordering::Relaxed) + 1;
        if self.fail_get_range_on.load(Ordering::Relaxed) == call {
            return Err(rvisor_blob::BlobError::NotFound(*id));
        }
        let mut out = self.inner.get_range(id, offset, len)?;
        if self.short_get_range_on.load(Ordering::Relaxed) == call {
            out.truncate(out.len().saturating_sub(1));
        }
        self.get_range_bytes
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        Ok(out)
    }

    fn head(
        &self,
        id: &rvisor_blob::BlobId,
    ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.inner.head(id)
    }

    fn delete(
        &self,
        id: &rvisor_blob::BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.inner.list(class)
    }
}

pub fn capture_spaces_stopped(
    sb: &TestSandbox,
    store: &Arc<dyn BlobStore>,
    spaces: &[(u64, Handle<AddressSpace>)],
    opts: CaptureOptions,
    lineage: &mut SnapshotLineage,
) -> Result<CommittedSnapshot, SnapshotError> {
    let input = CaptureInput {
        quiescence: &sb.quiescence,
        stw: &sb.stw,
        tasks: &sb.tasks,
        clock_rebase: Some(&sb.clocks),
        mm: Some(&sb.mm),
        address_spaces: spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let (frozen, stopped) =
        SnapshotEngine::prepare_snapshot_stopped(&input, opts, lineage, |_| {}, || Ok(()))?;
    let res = frozen.commit_to_store(store);
    let _ = stopped.resume();
    if let Ok(ref committed) = res {
        *lineage = committed.lineage.clone();
    }
    res
}

pub fn fill_pattern_pages(num_pages: usize, salt: u8) -> Vec<u8> {
    let mut data = vec![0u8; num_pages * PAGE_SIZE];
    for p in 0..num_pages {
        let page = &mut data[p * PAGE_SIZE..(p + 1) * PAGE_SIZE];
        page[0] = salt;
        page[1..9].copy_from_slice(&(p as u64).to_le_bytes());
        page[PAGE_SIZE - 1] = salt ^ (p as u8);
    }
    data
}
