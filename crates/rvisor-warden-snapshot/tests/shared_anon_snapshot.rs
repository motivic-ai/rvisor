#![forbid(unsafe_code)]

//! Integration tests for Issue #449: preserving anonymous `MAP_SHARED` memory
//! sharing across multiple address spaces on snapshot capture and restore
//! (full, delta round-trip, sub-range offset mapping, demand-zero anonymous
//! `MAP_SHARED` VMAs, and clean error rollback).

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::{AddressSpace, FileContent};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, ExtentRun, GuestRange, Host, HostError, HostRegion, MapSource,
    Platform, PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{MappingFlags, MappingKind, MmConfig, MmManager};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread, TableSet};
use rvisor_kernel_task::{ClockRebase, StopTheWorldCoordinator, TaskTables};
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_snapshot::{
    BlobProfile, CaptureInput, CaptureOptions, CommittedSnapshot, ExtentBacking, ExtentTreeConfig,
    ExtentTreeWriter, ExtentUpdate, FileContentDesc, HostResourceRebuilder, LogicalPageRange,
    MemorySpaceDesc, RebuildContext, RestoreInput, RestoreOptions, RestoreResult, SavedClocks,
    SchemaRegistry, SnapshotEngine, SnapshotError, SnapshotLineage, SnapshotManifest, SnapshotMode,
    SnapshotParts, VmaSnapshotDesc, address_space_object_id, file_content_object_id,
    is_shared_anon_object_id, shared_anon_object_id,
};

const PAGE_SIZE_U64: u64 = PAGE_SIZE as u64;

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
    fn new() -> Self {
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

fn ensure_host() {
    let h = TEST_HOST.get_or_init(SharedAnonTestHost::new);
    let _ = init_host(h);
}

fn read_host_extent_run(run: ExtentRun) -> Vec<u8> {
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

fn assert_shared_anon_vma(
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
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

struct TestSandbox {
    quiescence: Arc<QuiescenceDomain>,
    pool: Arc<ExtentPool>,
    mm: MmManager<MockPlatform>,
    tasks: TaskTables,
    stw: StopTheWorldCoordinator,
    clocks: ClockRebase,
}

impl TestSandbox {
    fn new() -> Self {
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

fn job(seq: u64) -> JobId {
    JobId::new(1, seq)
}

fn read_bytes(
    mm: &MmManager<MockPlatform>,
    as_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::AddressSpace>,
    va: u64,
    len: usize,
) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    mm.copy_in(as_h, va, &mut buf).expect("copy_in");
    buf
}

fn write_bytes(mm: &MmManager<MockPlatform>, as_h: Handle<AddressSpace>, va: u64, data: &[u8]) {
    mm.copy_out(as_h, va, data).expect("copy_out");
}

fn capture_spaces(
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

fn restore_sandbox(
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

fn teardown_sandbox(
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

#[test]
fn full_snapshot_restore_preserves_shared_anon_across_forked_spaces() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1000_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, b"initial-page-0-data");
    write_bytes(
        &src.mm,
        as_a,
        shared_va + PAGE_SIZE_U64,
        b"initial-page-1-data",
    );

    // Fork space B from space A: both share the anonymous MAP_SHARED pages.
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();
    assert_eq!(
        read_bytes(&src.mm, as_b, shared_va, 19),
        b"initial-page-0-data"
    );

    let mut lineage = SnapshotLineage::new();
    let input = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &[(1, as_a), (2, as_b)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let opts = CaptureOptions::durable_full(job(100), HostArch::Arm64);
    let committed =
        SnapshotEngine::capture_snapshot(&input, &store, opts, &mut lineage, |_| {}).unwrap();

    // Shared anonymous backing is deduplicated into a shared-anon FileContentDesc.
    assert!(
        !committed.manifest.file_contents.is_empty(),
        "expected shared-anon FileContentDesc in manifest"
    );
    assert!(
        committed
            .manifest
            .file_contents
            .iter()
            .all(|fc| is_shared_anon_object_id(fc.object_id))
    );

    // Verify both RestoreMode::Resume and RestoreMode::Clone preserve A <-> B sharing.
    for (idx, restore_opts) in [
        RestoreOptions::resume(1),
        RestoreOptions::clone_sandbox(1, job(200), Some("clone-net".into())),
    ]
    .into_iter()
    .enumerate()
    {
        let dst = TestSandbox::new();
        let dst_thread = dst.quiescence.register();
        let schema = SchemaRegistry::new();
        let mut deferred = DeferredList::new();
        let mut r_input = RestoreInput {
            schema_registry: &schema,
            clock_rebase: &dst.clocks,
            tasks: Some(&dst.tasks),
            mm: Some(&dst.mm),
            thread: Some(&dst_thread),
            deferred: Some(&mut deferred),
            tables: &mut [],
            resource_rebuilders: &[],
            identity_hook: None,
            clone_hooks: &[],
        };
        let restored = SnapshotEngine::restore_snapshot(
            &store,
            &committed.manifest_id,
            restore_opts,
            &mut r_input,
        )
        .unwrap();

        assert_eq!(restored.restored_spaces.len(), 2);
        assert!(restored.restored_files.is_empty());
        assert!(
            restored.lazy_backing_files.is_empty(),
            "shared-anon objects restore as anonymous MAP_SHARED, not lazy FileContents"
        );

        let ra = restored.restored_spaces[0].1;
        let rb = restored.restored_spaces[1].1;
        assert_shared_anon_vma(&dst.mm, ra, shared_va, 2 * PAGE_SIZE_U64);
        assert_shared_anon_vma(&dst.mm, rb, shared_va, 2 * PAGE_SIZE_U64);

        // 1. Pre-snapshot bytes visible in both spaces.
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, 19),
            b"initial-page-0-data",
            "mode {idx}: space A pre-snapshot page 0"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va + PAGE_SIZE_U64, 19),
            b"initial-page-1-data",
            "mode {idx}: space B pre-snapshot page 1"
        );

        // 2. Write through space A -> immediately visible in space B.
        write_bytes(&dst.mm, ra, shared_va, b"written-by-space-AA");
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, 19),
            b"written-by-space-AA",
            "mode {idx}: space B must observe space A write"
        );

        // 3. Write through space B -> immediately visible in space A.
        write_bytes(
            &dst.mm,
            rb,
            shared_va + PAGE_SIZE_U64,
            b"written-by-space-BB",
        );
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va + PAGE_SIZE_U64, 19),
            b"written-by-space-BB",
            "mode {idx}: space A must observe space B write"
        );

        for (_, as_h) in restored.restored_spaces {
            dst.mm.destroy_address_space(&dst_thread, as_h).unwrap();
        }
        for fc in restored.lazy_backing_files {
            dst.mm.destroy_file_content(&dst_thread, fc).unwrap();
        }
        // Only the trampoline page (1 frame) remains live until MmManager drops.
        drop(dst.mm);
        assert_eq!(dst.pool.live_frames(), 0, "mode {idx}: zero leaked frames");
    }

    src.mm.destroy_address_space(&thread, as_b).unwrap();
    src.mm.destroy_address_space(&thread, as_a).unwrap();
    drop(src.mm);
    assert_eq!(src.pool.live_frames(), 0);
}

#[test]
fn delta_snapshot_after_restore_preserves_shared_anon_and_untouched_pages() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x2000_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            3 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, &[0x11; 64]);
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, &[0x22; 64]);
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, &[0x33; 64]);

    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    // Snapshot 1 (Full).
    let mut lineage0 = SnapshotLineage::new();
    let cap1 = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &[(1, as_a), (2, as_b)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let snap1 = SnapshotEngine::capture_snapshot(
        &cap1,
        &store,
        CaptureOptions::durable_full(job(301), HostArch::Arm64),
        &mut lineage0,
        |_| {},
    )
    .unwrap();

    // Restore 1 into fresh sandbox.
    let mid = TestSandbox::new();
    let mid_thread = mid.quiescence.register();
    let schema = SchemaRegistry::new();
    let mut r_in1 = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &mid.clocks,
        tasks: Some(&mid.tasks),
        mm: Some(&mid.mm),
        thread: Some(&mid_thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res1 = SnapshotEngine::restore_snapshot(
        &store,
        &snap1.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in1,
    )
    .unwrap();
    let (a1, b1) = (res1.restored_spaces[0].1, res1.restored_spaces[1].1);
    assert!(res1.lazy_backing_files.is_empty());
    assert_eq!(res1.lineage.shared_anon_extents.len(), 1);
    assert!(res1.lineage.shared_anon_fcs.is_empty());
    assert_shared_anon_vma(&mid.mm, a1, shared_va, 3 * PAGE_SIZE_U64);
    assert_shared_anon_vma(&mid.mm, b1, shared_va, 3 * PAGE_SIZE_U64);

    write_bytes(&mid.mm, b1, shared_va + PAGE_SIZE_U64, &[0x99; 64]);
    assert_eq!(
        read_bytes(&mid.mm, a1, shared_va + PAGE_SIZE_U64, 64),
        vec![0x99; 64]
    );

    // Snapshot 2 (Delta) from restored sandbox using `res1.lineage`!
    let mut lineage1 = res1.lineage;
    let cap2 = CaptureInput {
        quiescence: &mid.quiescence,
        stw: &mid.stw,
        tasks: &mid.tasks,
        clock_rebase: Some(&mid.clocks),
        mm: Some(&mid.mm),
        address_spaces: &[(1, a1), (2, b1)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let snap2 = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(job(301), HostArch::Arm64),
        &mut lineage1,
        |_| {},
    )
    .unwrap();

    // Shared-anon object_id set must stay stable across restore -> delta capture.
    assert_eq!(
        snap2.manifest.file_contents, snap1.manifest.file_contents,
        "delta capture after restore must reuse the same shared-anon object IDs"
    );
    assert_eq!(
        snap2.stats.memory_data_bytes_written, PAGE_SIZE_U64,
        "only the mutated page should be uploaded in the delta"
    );

    // Restore 2 into a third fresh sandbox and verify delta mutation + untouched lazy pages + live sharing!
    let dst = TestSandbox::new();
    let dst_thread = dst.quiescence.register();
    let mut r_in2 = RestoreInput {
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
    let res2 = SnapshotEngine::restore_snapshot(
        &store,
        &snap2.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in2,
    )
    .unwrap();
    let (a2, b2) = (res2.restored_spaces[0].1, res2.restored_spaces[1].1);

    // Verify all 3 pages (untouched page 0, delta-mutated page 1, untouched page 2).
    assert_eq!(read_bytes(&dst.mm, a2, shared_va, 64), vec![0x11; 64]);
    assert_eq!(read_bytes(&dst.mm, b2, shared_va, 64), vec![0x11; 64]);
    assert_eq!(
        read_bytes(&dst.mm, a2, shared_va + PAGE_SIZE_U64, 64),
        vec![0x99; 64]
    );
    assert_eq!(
        read_bytes(&dst.mm, b2, shared_va + PAGE_SIZE_U64, 64),
        vec![0x99; 64]
    );
    assert_eq!(
        read_bytes(&dst.mm, a2, shared_va + 2 * PAGE_SIZE_U64, 64),
        vec![0x33; 64]
    );
    assert_eq!(
        read_bytes(&dst.mm, b2, shared_va + 2 * PAGE_SIZE_U64, 64),
        vec![0x33; 64]
    );

    // Verify live sharing STILL works after second restore (both directions).
    write_bytes(&dst.mm, a2, shared_va, &[0xAA; 64]);
    assert_eq!(read_bytes(&dst.mm, b2, shared_va, 64), vec![0xAA; 64]);
    write_bytes(&dst.mm, b2, shared_va + 2 * PAGE_SIZE_U64, &[0xBB; 64]);
    assert_eq!(
        read_bytes(&dst.mm, a2, shared_va + 2 * PAGE_SIZE_U64, 64),
        vec![0xBB; 64]
    );

    for (_, as_h) in res2.restored_spaces {
        dst.mm.destroy_address_space(&dst_thread, as_h).unwrap();
    }
    for fc in res2.lazy_backing_files {
        dst.mm.destroy_file_content(&dst_thread, fc).unwrap();
    }
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0);

    for (_, as_h) in res1.restored_spaces {
        mid.mm.destroy_address_space(&mid_thread, as_h).unwrap();
    }
    for fc in res1.lazy_backing_files {
        mid.mm.destroy_file_content(&mid_thread, fc).unwrap();
    }
    drop(mid.mm);
    assert_eq!(mid.pool.live_frames(), 0);

    src.mm.destroy_address_space(&thread, as_b).unwrap();
    src.mm.destroy_address_space(&thread, as_a).unwrap();
    drop(src.mm);
    assert_eq!(src.pool.live_frames(), 0);
}

#[test]
fn subrange_offset_mapping_preserves_shared_anon_aliasing() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va_a = 0x3000_0000u64;
    let va_b = 0x4000_0000u64;

    let as_a = src.mm.create_address_space(&thread).unwrap();
    let as_b = src.mm.create_address_space(&thread).unwrap();

    // Space A maps [0..2 pages], Space B maps [page 1..page 2] of the SAME shared extent.
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va_a,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_b,
            va_b,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();

    let shared_slice = src.pool.alloc_extent(2).unwrap();
    src.mm
        .map_shared_anon_slice(as_a, va_a, shared_slice)
        .unwrap();
    src.mm
        .map_shared_anon_slice(as_b, va_b, shared_slice.subrange(1, 1).unwrap())
        .unwrap();
    src.pool.release_range(shared_slice).unwrap();

    write_bytes(&src.mm, as_a, va_a, &[0xA0; 32]);
    write_bytes(&src.mm, as_a, va_a + PAGE_SIZE_U64, &[0xB1; 32]);
    assert_eq!(read_bytes(&src.mm, as_b, va_b, 32), vec![0xB1; 32]);

    // Capture Full snapshot S1.
    let mut lineage0 = SnapshotLineage::new();
    let cap1 = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &[(1, as_a), (2, as_b)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let snap1 = SnapshotEngine::capture_snapshot(
        &cap1,
        &store,
        CaptureOptions::durable_full(job(401), HostArch::Arm64),
        &mut lineage0,
        |_| {},
    )
    .unwrap();
    assert_eq!(snap1.manifest.file_contents.len(), 1);
    assert_eq!(snap1.manifest.file_contents[0].size, 2 * PAGE_SIZE_U64);

    // Restore 1 and verify offset aliasing.
    let mid = TestSandbox::new();
    let mid_thread = mid.quiescence.register();
    let schema = SchemaRegistry::new();
    let mut r_in1 = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &mid.clocks,
        tasks: Some(&mid.tasks),
        mm: Some(&mid.mm),
        thread: Some(&mid_thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[],
        identity_hook: None,
        clone_hooks: &[],
    };
    let res1 = SnapshotEngine::restore_snapshot(
        &store,
        &snap1.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in1,
    )
    .unwrap();
    let (a1, b1) = (res1.restored_spaces[0].1, res1.restored_spaces[1].1);
    assert!(res1.lazy_backing_files.is_empty());
    assert_shared_anon_vma(&mid.mm, a1, va_a, 2 * PAGE_SIZE_U64);
    assert_shared_anon_vma(&mid.mm, b1, va_b, PAGE_SIZE_U64);

    let pinned_b = mid.mm.pin_backing(b1, va_b, PAGE_SIZE_U64, true).unwrap();
    assert_eq!(&read_host_extent_run(pinned_b.extent)[..32], &[0xB1; 32]);
    drop(pinned_b);

    assert_eq!(read_bytes(&mid.mm, a1, va_a, 32), vec![0xA0; 32]);
    assert_eq!(
        read_bytes(&mid.mm, a1, va_a + PAGE_SIZE_U64, 32),
        vec![0xB1; 32]
    );
    assert_eq!(read_bytes(&mid.mm, b1, va_b, 32), vec![0xB1; 32]);

    // Write to page 1 in space A -> appears at offset 0 of space B.
    write_bytes(&mid.mm, a1, va_a + PAGE_SIZE_U64, &[0xCC; 32]);
    assert_eq!(read_bytes(&mid.mm, b1, va_b, 32), vec![0xCC; 32]);

    // Write to offset 0 in space B -> appears at page 1 of space A, page 0 untouched.
    write_bytes(&mid.mm, b1, va_b, &[0xDD; 32]);
    assert_eq!(
        read_bytes(&mid.mm, a1, va_a + PAGE_SIZE_U64, 32),
        vec![0xDD; 32]
    );
    assert_eq!(read_bytes(&mid.mm, a1, va_a, 32), vec![0xA0; 32]);

    // Delta snapshot S2 + Restore 2: sub-range offset aliasing must STILL hold!
    let mut lineage1 = res1.lineage;
    let cap2 = CaptureInput {
        quiescence: &mid.quiescence,
        stw: &mid.stw,
        tasks: &mid.tasks,
        clock_rebase: Some(&mid.clocks),
        mm: Some(&mid.mm),
        address_spaces: &[(1, a1), (2, b1)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let snap2 = SnapshotEngine::capture_snapshot(
        &cap2,
        &store,
        CaptureOptions::durable_delta(job(401), HostArch::Arm64),
        &mut lineage1,
        |_| {},
    )
    .unwrap();

    let dst = TestSandbox::new();
    let dst_thread = dst.quiescence.register();
    let mut r_in2 = RestoreInput {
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
    let res2 = SnapshotEngine::restore_snapshot(
        &store,
        &snap2.manifest_id,
        RestoreOptions::resume(1),
        &mut r_in2,
    )
    .unwrap();
    let (a2, b2) = (res2.restored_spaces[0].1, res2.restored_spaces[1].1);

    assert_eq!(read_bytes(&dst.mm, a2, va_a, 32), vec![0xA0; 32]);
    assert_eq!(
        read_bytes(&dst.mm, a2, va_a + PAGE_SIZE_U64, 32),
        vec![0xDD; 32]
    );
    assert_eq!(read_bytes(&dst.mm, b2, va_b, 32), vec![0xDD; 32]);

    write_bytes(&dst.mm, a2, va_a + PAGE_SIZE_U64, &[0xEE; 32]);
    assert_eq!(read_bytes(&dst.mm, b2, va_b, 32), vec![0xEE; 32]);

    for (_, as_h) in res2.restored_spaces {
        dst.mm.destroy_address_space(&dst_thread, as_h).unwrap();
    }
    for fc in res2.lazy_backing_files {
        dst.mm.destroy_file_content(&dst_thread, fc).unwrap();
    }
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0);

    for (_, as_h) in res1.restored_spaces {
        mid.mm.destroy_address_space(&mid_thread, as_h).unwrap();
    }
    for fc in res1.lazy_backing_files {
        mid.mm.destroy_file_content(&mid_thread, fc).unwrap();
    }
    drop(mid.mm);
    assert_eq!(mid.pool.live_frames(), 0);

    src.mm.destroy_address_space(&thread, as_b).unwrap();
    src.mm.destroy_address_space(&thread, as_a).unwrap();
    drop(src.mm);
    assert_eq!(src.pool.live_frames(), 0);
}

#[test]
fn demand_zero_shared_anon_without_resident_pages_restores_and_recaptures() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va = 0x5000_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();

    let mut lineage0 = SnapshotLineage::new();
    let snap1 = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(501), HostArch::Arm64),
        &mut lineage0,
    );
    assert!(snap1.manifest.file_contents.is_empty());
    let captured_vma = snap1.manifest.memory_spaces[0]
        .vmas
        .iter()
        .find(|v| v.start == va && v.len == 2 * PAGE_SIZE_U64)
        .expect("captured demand-zero VMA");
    assert_eq!(
        captured_vma.flags,
        MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0
    );
    assert!(captured_vma.file_object_id.is_none());

    let (mid, mid_thread, res1) =
        restore_sandbox(&store, &snap1.manifest_id, RestoreOptions::resume(1));
    let a1 = res1.restored_spaces[0].1;
    assert!(res1.lazy_backing_files.is_empty());
    assert_shared_anon_vma(&mid.mm, a1, va, 2 * PAGE_SIZE_U64);
    assert_eq!(
        read_bytes(&mid.mm, a1, va, 2 * PAGE_SIZE),
        vec![0u8; 2 * PAGE_SIZE]
    );

    write_bytes(&mid.mm, a1, va, b"demand-zero-page-0");
    write_bytes(&mid.mm, a1, va + PAGE_SIZE_U64, b"demand-zero-page-1");
    let pinned = mid.mm.pin_backing(a1, va, 2 * PAGE_SIZE_U64, true).unwrap();
    let pinned_bytes = read_host_extent_run(pinned.extent);
    assert_eq!(&pinned_bytes[..18], b"demand-zero-page-0");
    assert_eq!(
        &pinned_bytes[PAGE_SIZE..PAGE_SIZE + 18],
        b"demand-zero-page-1"
    );
    drop(pinned);

    let mut lineage1 = res1.lineage;
    let snap2 = capture_spaces(
        &mid,
        &store,
        &[(1, a1)],
        CaptureOptions::durable_delta(job(501), HostArch::Arm64),
        &mut lineage1,
    );
    assert_eq!(snap2.manifest.file_contents.len(), 1);
    assert!(is_shared_anon_object_id(
        snap2.manifest.file_contents[0].object_id
    ));

    let (dst, dst_thread, res2) =
        restore_sandbox(&store, &snap2.manifest_id, RestoreOptions::resume(1));
    let a2 = res2.restored_spaces[0].1;
    assert!(res2.lazy_backing_files.is_empty());
    assert_shared_anon_vma(&dst.mm, a2, va, 2 * PAGE_SIZE_U64);
    assert_eq!(read_bytes(&dst.mm, a2, va, 18), b"demand-zero-page-0");
    assert_eq!(
        read_bytes(&dst.mm, a2, va + PAGE_SIZE_U64, 18),
        b"demand-zero-page-1"
    );

    teardown_sandbox(dst, &dst_thread, &[a2], &res2.lazy_backing_files);
    teardown_sandbox(mid, &mid_thread, &[a1], &res1.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}

struct FailingRebuilder;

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

#[test]
fn restore_error_cleans_up_shared_anon_file_contents_without_leaks() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x6000_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, b"warm-shared-bytes");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let cap = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &[(1, as_a), (2, as_b)],
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let snap = SnapshotEngine::capture_snapshot(
        &cap,
        &store,
        CaptureOptions::durable_full(job(601), HostArch::Arm64),
        &mut lineage,
        |_| {},
    )
    .unwrap();

    let shared_oid = snap.manifest.file_contents[0].object_id;
    let profile = BlobProfile::new(
        "shared-anon-warm",
        vec![LogicalPageRange::new(shared_oid, 0, 2)],
    );

    let dst = TestSandbox::new();
    let dst_thread = dst.quiescence.register();
    let schema = SchemaRegistry::new();
    let fail = FailingRebuilder;
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(profile);
    r_opts.bulk_map_preloaded = true;

    let mut r_in = RestoreInput {
        schema_registry: &schema,
        clock_rebase: &dst.clocks,
        tasks: Some(&dst.tasks),
        mm: Some(&dst.mm),
        thread: Some(&dst_thread),
        deferred: None,
        tables: &mut [],
        resource_rebuilders: &[&fail],
        identity_hook: None,
        clone_hooks: &[],
    };
    let err = SnapshotEngine::restore_snapshot(&store, &snap.manifest_id, r_opts, &mut r_in)
        .err()
        .expect("expected injected restore failure");
    assert!(matches!(err, SnapshotError::HookFailed { .. }));

    // RAII cleanup guard must have destroyed all restored spaces and shared-anon FileContents
    // without leaking any frames or double-destroying handles.
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0);

    src.mm.destroy_address_space(&thread, as_b).unwrap();
    src.mm.destroy_address_space(&thread, as_a).unwrap();
    drop(src.mm);
    assert_eq!(src.pool.live_frames(), 0);
}

fn commit_manifest_with_tree(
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

fn commit_manifest_with_memory(
    store: &Arc<dyn BlobStore>,
    job_seq: u64,
    file_contents: Vec<FileContentDesc>,
    memory_spaces: Vec<MemorySpaceDesc>,
) -> BlobId {
    let writer = ExtentTreeWriter::new(store.as_ref(), ExtentTreeConfig::default()).unwrap();
    let (tree_root, _) = writer.apply_updates(None, &[]).unwrap();
    commit_manifest_with_tree(store, job_seq, tree_root, file_contents, memory_spaces)
}

fn assert_restore_invalid_manifest_no_leaks(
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

#[test]
fn shared_file_tail_page_keeps_original_byte_length() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x1000_0000;
    let size = PAGE_SIZE_U64 + 17;
    let oid = shared_anon_object_id(1);
    let id = commit_manifest_with_memory(
        &store,
        710,
        vec![FileContentDesc {
            object_id: oid,
            size,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: va,
                len: 2 * PAGE_SIZE_U64,
                prot: Prot::READ.0,
                kind: MappingKind::Anonymous as u8,
                flags: MappingFlags::SHARED.0,
                file_object_id: Some(oid),
                file_offset: 0,
            }],
        }],
    );
    let dst = TestSandbox::new();
    let thread = dst.quiescence.register();
    let schema = SchemaRegistry::new();
    let mut input = RestoreInput {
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
    let restored =
        SnapshotEngine::restore_snapshot(&store, &id, RestoreOptions::resume(1), &mut input)
            .unwrap();
    let space = restored.restored_spaces[0].1;
    let file = restored.lazy_backing_files[0];
    assert_eq!(dst.mm.file_content_size(file).unwrap(), size);
    assert_eq!(
        read_bytes(&dst.mm, space, va + 2 * PAGE_SIZE_U64 - 1, 1),
        [0]
    );
    dst.mm.destroy_address_space(&thread, space).unwrap();
    dst.mm.destroy_file_content(&thread, file).unwrap();
    drop(dst.mm);
    assert_eq!(dst.pool.live_frames(), 0);
}

#[test]
fn restore_rejects_missing_shared_anon_file_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let valid_oid = shared_anon_object_id(1);
    let missing_oid = shared_anon_object_id(99);
    let manifest_id = commit_manifest_with_memory(
        &store,
        701,
        vec![FileContentDesc {
            object_id: valid_oid,
            size: PAGE_SIZE_U64,
        }],
        vec![
            MemorySpaceDesc {
                object_id: address_space_object_id(1),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::Anonymous as u8,
                    flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                    file_object_id: Some(valid_oid),
                    file_offset: 0,
                }],
            },
            MemorySpaceDesc {
                object_id: address_space_object_id(2),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::Anonymous as u8,
                    flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                    file_object_id: Some(missing_oid),
                    file_offset: 0,
                }],
            },
        ],
    );

    assert_restore_invalid_manifest_no_leaks(&store, &manifest_id);
}

#[test]
fn restore_rejects_non_shared_vma_referencing_shared_anon_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let shared_oid = shared_anon_object_id(1);
    let manifest_id = commit_manifest_with_memory(
        &store,
        702,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: PAGE_SIZE_U64,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: 0x1000_0000,
                len: PAGE_SIZE_U64,
                prot: Prot::READ.union(Prot::WRITE).0,
                kind: MappingKind::Anonymous as u8,
                // Private (non-MAP_SHARED) VMA referencing a shared_anon object_id.
                flags: MappingFlags::ANONYMOUS.0,
                file_object_id: Some(shared_oid),
                file_offset: 0,
            }],
        }],
    );

    assert_restore_invalid_manifest_no_leaks(&store, &manifest_id);
}

#[test]
fn restore_rejects_out_of_bounds_and_overflowing_shared_anon_vma() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let shared_oid = shared_anon_object_id(1);

    // Out-of-bounds: file_offset (1 page) + len (2 pages) > fc_desc.size (2 pages).
    let oob_manifest_id = commit_manifest_with_memory(
        &store,
        703,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: 2 * PAGE_SIZE_U64,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: 0x1000_0000,
                len: 2 * PAGE_SIZE_U64,
                prot: Prot::READ.union(Prot::WRITE).0,
                kind: MappingKind::Anonymous as u8,
                flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                file_object_id: Some(shared_oid),
                file_offset: PAGE_SIZE_U64,
            }],
        }],
    );
    assert_restore_invalid_manifest_no_leaks(&store, &oob_manifest_id);

    // Overflowing: file_offset (u64::MAX) + len (1 page) overflows u64.
    let overflow_manifest_id = commit_manifest_with_memory(
        &store,
        704,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: 2 * PAGE_SIZE_U64,
        }],
        vec![MemorySpaceDesc {
            object_id: address_space_object_id(1),
            brk_start: 0,
            brk_current: 0,
            vmas: vec![VmaSnapshotDesc {
                start: 0x1000_0000,
                len: PAGE_SIZE_U64,
                prot: Prot::READ.union(Prot::WRITE).0,
                kind: MappingKind::Anonymous as u8,
                flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                file_object_id: Some(shared_oid),
                file_offset: u64::MAX,
            }],
        }],
    );
    assert_restore_invalid_manifest_no_leaks(&store, &overflow_manifest_id);
}

#[test]
fn restore_rejects_duplicate_file_content_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    // Duplicate shared_anon FileContentDesc object_id.
    let dup_shared_manifest_id = commit_manifest_with_memory(
        &store,
        705,
        vec![
            FileContentDesc {
                object_id: shared_anon_object_id(1),
                size: PAGE_SIZE_U64,
            },
            FileContentDesc {
                object_id: shared_anon_object_id(1),
                size: 2 * PAGE_SIZE_U64,
            },
        ],
        Vec::new(),
    );
    assert_restore_invalid_manifest_no_leaks(&store, &dup_shared_manifest_id);

    // Duplicate regular FileContentDesc object_id after a distinct entry.
    let dup_file_manifest_id = commit_manifest_with_memory(
        &store,
        706,
        vec![
            FileContentDesc {
                object_id: shared_anon_object_id(1),
                size: PAGE_SIZE_U64,
            },
            FileContentDesc {
                object_id: file_content_object_id(7),
                size: PAGE_SIZE_U64,
            },
            FileContentDesc {
                object_id: file_content_object_id(7),
                size: PAGE_SIZE_U64,
            },
        ],
        Vec::new(),
    );
    assert_restore_invalid_manifest_no_leaks(&store, &dup_file_manifest_id);
}

#[test]
fn restore_rejects_mixed_anonymous_and_file_vmas_for_shared_anon_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let shared_oid = shared_anon_object_id(1);
    let manifest_id = commit_manifest_with_memory(
        &store,
        707,
        vec![FileContentDesc {
            object_id: shared_oid,
            size: PAGE_SIZE_U64,
        }],
        vec![
            MemorySpaceDesc {
                object_id: address_space_object_id(1),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::Anonymous as u8,
                    flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
                    file_object_id: Some(shared_oid),
                    file_offset: 0,
                }],
            },
            MemorySpaceDesc {
                object_id: address_space_object_id(2),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![VmaSnapshotDesc {
                    start: 0x1000_0000,
                    len: PAGE_SIZE_U64,
                    prot: Prot::READ.union(Prot::WRITE).0,
                    kind: MappingKind::File as u8,
                    flags: MappingFlags::SHARED.0,
                    file_object_id: Some(shared_oid),
                    file_offset: 0,
                }],
            },
        ],
    );
    assert_restore_invalid_manifest_no_leaks(&store, &manifest_id);
}

#[test]
fn restored_shared_anon_pin_backing_and_vma_identity() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1200_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut page0 = vec![0u8; PAGE_SIZE];
    page0[..20].copy_from_slice(b"cuda-shared-page-000");
    let mut page1 = vec![0u8; PAGE_SIZE];
    page1[..20].copy_from_slice(b"cuda-shared-page-111");
    write_bytes(&src.mm, as_a, shared_va, &page0);
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, &page1);
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(801), HostArch::Arm64),
        &mut lineage,
    );

    let (dst, dst_thread, restored) =
        restore_sandbox(&store, &snap.manifest_id, RestoreOptions::resume(1));
    assert!(restored.lazy_backing_files.is_empty());
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    assert_shared_anon_vma(&dst.mm, ra, shared_va, 2 * PAGE_SIZE_U64);
    assert_shared_anon_vma(&dst.mm, rb, shared_va, 2 * PAGE_SIZE_U64);

    let pinned = dst
        .mm
        .pin_backing(ra, shared_va, 2 * PAGE_SIZE_U64, true)
        .unwrap();
    let pinned_bytes = read_host_extent_run(pinned.extent);
    assert_eq!(pinned_bytes.len(), 2 * PAGE_SIZE);
    assert_eq!(&pinned_bytes[..PAGE_SIZE], page0.as_slice());
    assert_eq!(&pinned_bytes[PAGE_SIZE..], page1.as_slice());

    write_bytes(&dst.mm, rb, shared_va, b"sibling-dma-visible!");
    let updated = read_host_extent_run(pinned.extent);
    assert_eq!(&updated[..20], b"sibling-dma-visible!");
    drop(pinned);

    teardown_sandbox(dst, &dst_thread, &[ra, rb], &restored.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn partly_resident_shared_anon_object_zeroes_and_shares_untouched_pages() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let va = 0x1400_0000u64;
    let oid = shared_anon_object_id(1);
    let mut page0 = vec![0u8; PAGE_SIZE];
    page0[..12].copy_from_slice(b"sparse-page0");
    let mut page2 = vec![0u8; PAGE_SIZE];
    page2[..12].copy_from_slice(b"sparse-page2");
    let b0 = store.put_data(&page0).unwrap().0;
    let b2 = store.put_data(&page2).unwrap().0;

    let writer = ExtentTreeWriter::new(store.as_ref(), ExtentTreeConfig::default()).unwrap();
    let (tree_root, _) = writer
        .apply_updates(
            None,
            &[
                ExtentUpdate::set(
                    oid,
                    0,
                    1,
                    ExtentBacking::Blob {
                        blob_id: b0,
                        blob_offset: 0,
                        len: PAGE_SIZE as u32,
                    },
                ),
                ExtentUpdate::set(
                    oid,
                    2,
                    1,
                    ExtentBacking::Blob {
                        blob_id: b2,
                        blob_offset: 0,
                        len: PAGE_SIZE as u32,
                    },
                ),
            ],
        )
        .unwrap();

    let vma = VmaSnapshotDesc {
        start: va,
        len: 3 * PAGE_SIZE_U64,
        prot: Prot::READ.union(Prot::WRITE).0,
        kind: MappingKind::Anonymous as u8,
        flags: MappingFlags::SHARED.union(MappingFlags::ANONYMOUS).0,
        file_object_id: Some(oid),
        file_offset: 0,
    };
    let manifest_id = commit_manifest_with_tree(
        &store,
        802,
        tree_root,
        vec![FileContentDesc {
            object_id: oid,
            size: 3 * PAGE_SIZE_U64,
        }],
        vec![
            MemorySpaceDesc {
                object_id: address_space_object_id(1),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![vma],
            },
            MemorySpaceDesc {
                object_id: address_space_object_id(2),
                brk_start: 0,
                brk_current: 0,
                vmas: vec![vma],
            },
        ],
    );

    let (dst, thread, restored) = restore_sandbox(&store, &manifest_id, RestoreOptions::resume(1));
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);

    assert_eq!(read_bytes(&dst.mm, ra, va, 12), b"sparse-page0");
    assert_eq!(
        read_bytes(&dst.mm, ra, va + PAGE_SIZE_U64, PAGE_SIZE),
        vec![0u8; PAGE_SIZE]
    );
    assert_eq!(
        read_bytes(&dst.mm, rb, va + PAGE_SIZE_U64, PAGE_SIZE),
        vec![0u8; PAGE_SIZE]
    );
    assert_eq!(
        read_bytes(&dst.mm, rb, va + 2 * PAGE_SIZE_U64, 12),
        b"sparse-page2"
    );

    write_bytes(&dst.mm, ra, va + PAGE_SIZE_U64, b"first-touch-shared");
    assert_eq!(
        read_bytes(&dst.mm, rb, va + PAGE_SIZE_U64, 18),
        b"first-touch-shared"
    );

    let pinned = dst.mm.pin_backing(rb, va, 3 * PAGE_SIZE_U64, true).unwrap();
    let host_bytes = read_host_extent_run(pinned.extent);
    assert_eq!(&host_bytes[..12], b"sparse-page0");
    assert_eq!(
        &host_bytes[PAGE_SIZE..PAGE_SIZE + 18],
        b"first-touch-shared"
    );
    assert_eq!(
        &host_bytes[2 * PAGE_SIZE..2 * PAGE_SIZE + 12],
        b"sparse-page2"
    );
    drop(pinned);

    teardown_sandbox(dst, &thread, &[ra, rb], &restored.lazy_backing_files);
}

#[test]
fn second_full_and_delta_snapshot_after_restore_and_partial_unmap() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1600_0000u64;
    let extra_va = 0x1700_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            3 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, &[0x11; 32]);
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, &[0x22; 32]);
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, &[0x33; 32]);
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage0 = SnapshotLineage::new();
    let snap1 = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(803), HostArch::Arm64),
        &mut lineage0,
    );

    let (mid, mid_thread, res1) =
        restore_sandbox(&store, &snap1.manifest_id, RestoreOptions::resume(1));
    let (a1, b1) = (res1.restored_spaces[0].1, res1.restored_spaces[1].1);
    write_bytes(&mid.mm, a1, shared_va + PAGE_SIZE_U64, &[0x77; 32]);
    mid.mm
        .mmap_anonymous(
            &mid_thread,
            a1,
            extra_va,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&mid.mm, a1, extra_va, &[0x55; 32]);

    let mut lineage1 = res1.lineage;
    let snap_full2 = capture_spaces(
        &mid,
        &store,
        &[(1, a1), (2, b1)],
        CaptureOptions::durable_full(job(804), HostArch::Arm64),
        &mut lineage1,
    );
    assert_eq!(snap_full2.manifest.file_contents.len(), 2);
    assert_eq!(
        snap_full2.manifest.file_contents[0].object_id,
        snap1.manifest.file_contents[0].object_id
    );
    assert_ne!(
        snap_full2.manifest.file_contents[1].object_id,
        snap1.manifest.file_contents[0].object_id
    );

    let (dst_full, dst_full_thread, res_full) =
        restore_sandbox(&store, &snap_full2.manifest_id, RestoreOptions::resume(1));
    let (af, bf) = (res_full.restored_spaces[0].1, res_full.restored_spaces[1].1);
    assert_eq!(
        read_bytes(&dst_full.mm, bf, shared_va + PAGE_SIZE_U64, 32),
        vec![0x77; 32]
    );
    assert_eq!(read_bytes(&dst_full.mm, af, extra_va, 32), vec![0x55; 32]);
    write_bytes(&dst_full.mm, bf, shared_va, &[0x88; 32]);
    assert_eq!(read_bytes(&dst_full.mm, af, shared_va, 32), vec![0x88; 32]);

    dst_full
        .mm
        .munmap(
            &dst_full_thread,
            af,
            shared_va + 2 * PAGE_SIZE_U64,
            PAGE_SIZE_U64,
        )
        .unwrap();
    dst_full
        .mm
        .munmap(
            &dst_full_thread,
            bf,
            shared_va + 2 * PAGE_SIZE_U64,
            PAGE_SIZE_U64,
        )
        .unwrap();
    let mut lineage2 = res_full.lineage;
    let snap_delta = capture_spaces(
        &dst_full,
        &store,
        &[(1, af), (2, bf)],
        CaptureOptions::durable_delta(job(804), HostArch::Arm64),
        &mut lineage2,
    );
    assert_eq!(snap_delta.manifest.file_contents[0].size, 2 * PAGE_SIZE_U64);

    let (dst_delta, dst_delta_thread, res_delta) =
        restore_sandbox(&store, &snap_delta.manifest_id, RestoreOptions::resume(1));
    let (ad, bd) = (
        res_delta.restored_spaces[0].1,
        res_delta.restored_spaces[1].1,
    );
    assert_shared_anon_vma(&dst_delta.mm, ad, shared_va, 2 * PAGE_SIZE_U64);
    assert_eq!(read_bytes(&dst_delta.mm, ad, shared_va, 32), vec![0x88; 32]);
    assert_eq!(
        read_bytes(&dst_delta.mm, bd, shared_va + PAGE_SIZE_U64, 32),
        vec![0x77; 32]
    );
    let tree = res_delta.extent_tree.as_ref().unwrap();
    assert!(
        tree.lookup_page(snap_delta.manifest.file_contents[0].object_id, 2)
            .unwrap()
            .is_none(),
        "unmapped page 2 must be removed from the delta extent tree"
    );

    teardown_sandbox(
        dst_delta,
        &dst_delta_thread,
        &[ad, bd],
        &res_delta.lazy_backing_files,
    );
    teardown_sandbox(
        dst_full,
        &dst_full_thread,
        &[af, bf],
        &res_full.lazy_backing_files,
    );
    teardown_sandbox(mid, &mid_thread, &[a1, b1], &res1.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn unmapped_restored_shared_anon_object_id_is_not_reused_by_delta() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va1 = 0x1680_0000u64;
    let va2 = 0x1690_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va1,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, va1, b"first-shared-obj");

    let mut lineage0 = SnapshotLineage::new();
    let snap1 = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(808), HostArch::Arm64),
        &mut lineage0,
    );
    let oid1 = snap1.manifest.file_contents[0].object_id;

    let (mid, mid_thread, res1) =
        restore_sandbox(&store, &snap1.manifest_id, RestoreOptions::resume(1));
    let a1 = res1.restored_spaces[0].1;
    mid.mm.munmap(&mid_thread, a1, va1, PAGE_SIZE_U64).unwrap();

    let mut lineage1 = res1.lineage;
    let snap_unmap = capture_spaces(
        &mid,
        &store,
        &[(1, a1)],
        CaptureOptions::durable_delta(job(808), HostArch::Arm64),
        &mut lineage1,
    );
    assert!(snap_unmap.manifest.file_contents.is_empty());

    mid.mm
        .mmap_anonymous(
            &mid_thread,
            a1,
            va2,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&mid.mm, a1, va2, b"second-shared-obj");

    let snap_new = capture_spaces(
        &mid,
        &store,
        &[(1, a1)],
        CaptureOptions::durable_delta(job(808), HostArch::Arm64),
        &mut lineage1,
    );
    assert_eq!(snap_new.manifest.file_contents.len(), 1);
    assert_ne!(snap_new.manifest.file_contents[0].object_id, oid1);

    let (dst, dst_thread, res2) =
        restore_sandbox(&store, &snap_new.manifest_id, RestoreOptions::resume(1));
    let a2 = res2.restored_spaces[0].1;
    assert_eq!(read_bytes(&dst.mm, a2, va2, 17), b"second-shared-obj");

    teardown_sandbox(dst, &dst_thread, &[a2], &res2.lazy_backing_files);
    teardown_sandbox(mid, &mid_thread, &[a1], &res1.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}

#[test]
fn fork_cow_after_restore_preserves_shared_anon_across_parent_child_and_sibling() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1800_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, b"before-fork-after-restore");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(805), HostArch::Arm64),
        &mut lineage,
    );

    let (dst, dst_thread, restored) =
        restore_sandbox(&store, &snap.manifest_id, RestoreOptions::resume(1));
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    let rc = dst.mm.fork_cow(&dst_thread, ra).unwrap();
    assert_shared_anon_vma(&dst.mm, rc, shared_va, 2 * PAGE_SIZE_U64);

    assert_eq!(
        read_bytes(&dst.mm, rc, shared_va, 25),
        b"before-fork-after-restore"
    );
    write_bytes(&dst.mm, rc, shared_va, b"written-by-post-restore-C");
    assert_eq!(
        read_bytes(&dst.mm, ra, shared_va, 25),
        b"written-by-post-restore-C"
    );
    assert_eq!(
        read_bytes(&dst.mm, rb, shared_va, 25),
        b"written-by-post-restore-C"
    );

    teardown_sandbox(
        dst,
        &dst_thread,
        &[rc, ra, rb],
        &restored.lazy_backing_files,
    );
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn munmap_and_exit_release_all_shared_anon_extents() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1a00_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            4 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    for i in 0..4u64 {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + i * PAGE_SIZE_U64,
            &[0x40 + i as u8; 16],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(806), HostArch::Arm64),
        &mut lineage,
    );

    let (dst, dst_thread, restored) =
        restore_sandbox(&store, &snap.manifest_id, RestoreOptions::resume(1));
    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    let baseline_frames = dst.pool.live_frames();
    assert!(baseline_frames >= 4);

    dst.mm
        .munmap(&dst_thread, ra, shared_va, 4 * PAGE_SIZE_U64)
        .unwrap();
    assert_eq!(dst.pool.live_frames(), baseline_frames);

    dst.mm
        .munmap(&dst_thread, rb, shared_va, 2 * PAGE_SIZE_U64)
        .unwrap();
    assert_eq!(dst.pool.live_frames(), baseline_frames - 2);

    dst.mm
        .munmap(
            &dst_thread,
            rb,
            shared_va + 2 * PAGE_SIZE_U64,
            2 * PAGE_SIZE_U64,
        )
        .unwrap();
    assert_eq!(dst.pool.live_frames(), baseline_frames - 4);

    teardown_sandbox(dst, &dst_thread, &[ra, rb], &restored.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

struct CountingStore {
    inner: MemoryStore,
    put_calls: AtomicU64,
    put_bytes: AtomicU64,
    get_bytes: AtomicU64,
    get_range_calls: AtomicU64,
    get_range_bytes: AtomicU64,
    fail_put_on: AtomicU64,
    fail_get_range_on: AtomicU64,
    short_get_range_on: AtomicU64,
}

impl CountingStore {
    fn new() -> Self {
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

    fn reset_counts(&self) {
        self.put_calls.store(0, Ordering::Relaxed);
        self.put_bytes.store(0, Ordering::Relaxed);
        self.get_bytes.store(0, Ordering::Relaxed);
        self.get_range_calls.store(0, Ordering::Relaxed);
        self.get_range_bytes.store(0, Ordering::Relaxed);
        self.fail_put_on.store(0, Ordering::Relaxed);
        self.fail_get_range_on.store(0, Ordering::Relaxed);
        self.short_get_range_on.store(0, Ordering::Relaxed);
    }

    fn bytes_read(&self) -> u64 {
        self.get_bytes.load(Ordering::Relaxed) + self.get_range_bytes.load(Ordering::Relaxed)
    }

    fn bytes_written(&self) -> u64 {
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

#[test]
fn warm_preload_and_profile_recorder_for_shared_anon_restore() {
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1c00_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            3 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, b"warm-page-0");
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, b"warm-page-1");
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, b"cold-page-2");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(807), HostArch::Arm64),
        &mut lineage,
    );
    let shared_oid = snap.manifest.file_contents[0].object_id;

    counting.get_range_calls.store(0, Ordering::Relaxed);
    let mut r_opts = RestoreOptions::resume(1);
    r_opts.preload_profile = Some(BlobProfile::new(
        "shared-anon-prof",
        vec![LogicalPageRange::new(shared_oid, 0, 2)],
    ));
    r_opts.bulk_map_preloaded = true;
    r_opts.record_profile_key = Some("recorded-shared-anon".into());

    let (dst, dst_thread, restored) = restore_sandbox(&store, &snap.manifest_id, r_opts);
    assert_eq!(restored.preload_report.pages_preloaded, 2);
    assert!(restored.warm_cache.as_ref().unwrap().is_empty());
    assert_eq!(counting.get_range_calls.load(Ordering::Relaxed), 2);
    let recorded = restored.profile_recorder.as_ref().unwrap().snapshot();
    assert_eq!(
        recorded.entries,
        vec![LogicalPageRange::new(shared_oid, 0, 3)]
    );

    let (ra, rb) = (restored.restored_spaces[0].1, restored.restored_spaces[1].1);
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, 11), b"warm-page-0");
    assert_eq!(
        read_bytes(&dst.mm, rb, shared_va + PAGE_SIZE_U64, 11),
        b"warm-page-1"
    );
    assert_eq!(
        read_bytes(&dst.mm, ra, shared_va + 2 * PAGE_SIZE_U64, 11),
        b"cold-page-2"
    );

    teardown_sandbox(dst, &dst_thread, &[ra, rb], &restored.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn restore_rejects_unreferenced_shared_anon_object_id() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let va_kept = 0x1d00_0000u64;
    let va_orphan = 0x1e00_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va_kept,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va_orphan,
            PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, va_kept, b"kept-shared-anon");
    write_bytes(&src.mm, as_a, va_orphan, b"orphan-shared-anon");

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(809), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(snap.manifest.file_contents.len(), 2);
    let orphan_oid = snap.manifest.file_contents[1].object_id;
    assert!(is_shared_anon_object_id(orphan_oid));

    // Drop every VMA that names `orphan_oid` while keeping its FileContentDesc.
    let mut altered = snap.manifest.clone();
    for space in &mut altered.memory_spaces {
        space.vmas.retain(|v| v.file_object_id != Some(orphan_oid));
    }
    let (altered_id, _) = altered.commit(store.as_ref()).unwrap();

    assert_restore_invalid_manifest_no_leaks(&store, &altered_id);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}

#[test]
fn restore_shared_anon_extent_blob_read_error_releases_allocated_extent() {
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();
    let src = TestSandbox::new();
    let thread = src.quiescence.register();

    let rw = Prot::READ.union(Prot::WRITE);
    let shared_va = 0x1f00_0000u64;
    let as_a = src.mm.create_address_space(&thread).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            2 * PAGE_SIZE_U64,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, shared_va, b"extent-page-0");
    write_bytes(&src.mm, as_a, shared_va + PAGE_SIZE_U64, b"extent-page-1");
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let snap = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(810), HostArch::Arm64),
        &mut lineage,
    );

    let expect_failed_restore = |short_on: u64, fail_on: u64, what: &str| -> SnapshotError {
        counting.get_range_calls.store(0, Ordering::Relaxed);
        counting
            .short_get_range_on
            .store(short_on, Ordering::Relaxed);
        counting.fail_get_range_on.store(fail_on, Ordering::Relaxed);

        let dst = TestSandbox::new();
        let dst_thread = dst.quiescence.register();
        let frames_before = dst.pool.live_frames();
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
        let err = SnapshotEngine::restore_snapshot(
            &store,
            &snap.manifest_id,
            RestoreOptions::resume(1),
            &mut r_in,
        )
        .err()
        .unwrap_or_else(|| panic!("expected restore error on {what}"));
        assert_eq!(
            counting.get_range_calls.load(Ordering::Relaxed),
            1,
            "expected exactly one get_range call on {what}"
        );
        assert_eq!(
            dst.pool.live_frames(),
            frames_before,
            "allocated shared-anon extent must be released on {what}"
        );
        drop(dst.mm);
        assert_eq!(dst.pool.live_frames(), 0);
        err
    };

    // 1. Short blob read inside `restore_shared_anon_extent` after `alloc_extent`.
    let err = expect_failed_restore(1, 0, "short read");
    assert!(
        matches!(err, SnapshotError::InvalidExtentTree(_)),
        "expected InvalidExtentTree on short read, got {err:?}"
    );

    // 2. Store error inside `restore_shared_anon_extent` after `alloc_extent`.
    let err = expect_failed_restore(0, 1, "store error");
    assert!(
        matches!(err, SnapshotError::Blob(_)),
        "expected Blob error on failed read, got {err:?}"
    );

    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

fn capture_spaces_stopped(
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

#[test]
fn stop_style_shared_anon_capture_restores_identically_and_rolls_back_on_commit_failure() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2000_0000u64;
    let num_pages = 8usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = vec![0u8; num_pages * PAGE_SIZE];
    for p in 0..num_pages {
        let mut page = [0u8; PAGE_SIZE];
        page[0] = (p as u8).wrapping_add(0x41);
        page[1..9].copy_from_slice(&(0x1000_u64 + p as u64).to_le_bytes());
        page[PAGE_SIZE - 1] = 0xEE ^ (p as u8);
        write_bytes(&src.mm, as_a, shared_va + (p as u64) * PAGE_SIZE_U64, &page);
        expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].copy_from_slice(&page);
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    // `prepare_snapshot_stw` must reject `world_stays_stopped_through_commit`.
    {
        let mut bad_opts = CaptureOptions::durable_full(job(900), HostArch::Arm64);
        bad_opts.world_stays_stopped_through_commit = true;
        let input = CaptureInput {
            quiescence: &src.quiescence,
            stw: &src.stw,
            tasks: &src.tasks,
            clock_rebase: Some(&src.clocks),
            mm: Some(&src.mm),
            address_spaces: &[(1, as_a), (2, as_b)],
            file_contents: &[],
            tables: &[],
            secrets_provider: None,
        };
        let err =
            SnapshotEngine::prepare_snapshot_stw(&input, bad_opts, &SnapshotLineage::new(), |_| {})
                .err()
                .expect("prepare_snapshot_stw must reject world_stays_stopped_through_commit");
        assert!(matches!(err, SnapshotError::InvalidArgument(_)));
    }

    // Compare `Stop`-style capture with the option set and without.
    let mut lineage_with = SnapshotLineage::new();
    let mut opts_with = CaptureOptions::durable_full(job(901), HostArch::Arm64);
    opts_with.world_stays_stopped_through_commit = true;
    let snap_with = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        opts_with,
        &mut lineage_with,
    )
    .unwrap();

    let mut lineage_without = SnapshotLineage::new();
    let opts_without = CaptureOptions::durable_full(job(902), HostArch::Arm64);
    let snap_without = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        opts_without,
        &mut lineage_without,
    )
    .unwrap();

    for (label, manifest_id) in [
        ("with_option", snap_with.manifest_id),
        ("without_option", snap_without.manifest_id),
    ] {
        let (dst, dst_thread, res) =
            restore_sandbox(&store, &manifest_id, RestoreOptions::resume(1));
        let ra = res.restored_spaces[0].1;
        let rb = res.restored_spaces[1].1;
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, expected.len()),
            expected,
            "{label} as_a"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, expected.len()),
            expected,
            "{label} as_b"
        );
        // Verify sharing is preserved between both restored address spaces.
        write_bytes(&dst.mm, rb, shared_va + PAGE_SIZE_U64, b"ping-shared");
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va + PAGE_SIZE_U64, 11),
            b"ping-shared",
            "{label} sharing"
        );
        teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    }

    // Mutate page 3 from as_b, then fail commit with `world_stays_stopped_through_commit = true`.
    let page3_va = shared_va + 3 * PAGE_SIZE_U64;
    let mut updated_page3 = [0u8; PAGE_SIZE];
    updated_page3[..12].copy_from_slice(b"after-fail-3");
    write_bytes(&src.mm, as_b, page3_va, &updated_page3);

    let runs_before = src
        .mm
        .resident_runs_in_range(as_a, shared_va, shared_va + map_len)
        .unwrap();
    let shared_slice = runs_before[0].1;
    let refcount_before = src
        .pool
        .page_refcount(shared_slice.extent, shared_slice.start_page + 3);
    let live_frames_before = src.pool.live_frames();
    assert!(
        src.pool
            .is_page_dirty(shared_slice.extent, shared_slice.start_page + 3)
    );

    counting.reset_counts();
    counting.fail_put_on.store(1, Ordering::Relaxed);
    let mut fail_opts = CaptureOptions::durable_delta(job(903), HostArch::Arm64);
    fail_opts.world_stays_stopped_through_commit = true;
    let err = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        fail_opts,
        &mut lineage_with,
    )
    .expect_err("commit must fail on store put error");
    assert!(matches!(err, SnapshotError::Blob(_)));

    assert_eq!(
        src.pool.live_frames(),
        live_frames_before,
        "live_frames must be unchanged after failed commit"
    );
    assert_eq!(
        src.pool
            .page_refcount(shared_slice.extent, shared_slice.start_page + 3),
        refcount_before,
        "extent page refcount must be unchanged after failed commit"
    );
    assert!(
        src.pool
            .is_page_dirty(shared_slice.extent, shared_slice.start_page + 3),
        "dirty bit must be restored after failed commit"
    );

    // Next delta capture must still see the dirty page and persist updated_page3.
    counting.reset_counts();
    let mut retry_opts = CaptureOptions::durable_delta(job(904), HostArch::Arm64);
    retry_opts.world_stays_stopped_through_commit = true;
    let retry_snap = capture_spaces_stopped(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        retry_opts,
        &mut lineage_with,
    )
    .unwrap();

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &retry_snap.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    let rb = res.restored_spaces[1].1;
    expected[3 * PAGE_SIZE..4 * PAGE_SIZE].copy_from_slice(&updated_page3);
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, rb, shared_va, expected.len()), expected);

    teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

fn fill_pattern_pages(num_pages: usize, salt: u8) -> Vec<u8> {
    let mut data = vec![0u8; num_pages * PAGE_SIZE];
    for p in 0..num_pages {
        let page = &mut data[p * PAGE_SIZE..(p + 1) * PAGE_SIZE];
        page[0] = salt;
        page[1..9].copy_from_slice(&(p as u64).to_le_bytes());
        page[PAGE_SIZE - 1] = salt ^ (p as u8);
    }
    data
}

#[test]
fn live_delta_shared_anon_copies_and_writes_only_changed_pages() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2100_0000u64;
    let num_pages = 64usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = fill_pattern_pages(num_pages, 0x31);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(910), HostArch::Arm64),
        &mut lineage,
    );

    // 1. Delta with nothing written reads and writes no page payload.
    counting.reset_counts();
    let empty_delta = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_delta(job(911), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(empty_delta.stats.clean_pages_reused, num_pages as u64);
    assert_eq!(empty_delta.stats.dirty_pages_scanned, 0);
    assert_eq!(empty_delta.stats.memory_data_bytes_written, 0);
    assert_eq!(counting.bytes_read(), 0);
    assert!(
        counting.bytes_written() < PAGE_SIZE_U64,
        "empty delta wrote {} B (expected manifest/tree metadata only)",
        counting.bytes_written()
    );

    // 2. Write one page from the second address space (as_b).
    let mut page17 = [0u8; PAGE_SIZE];
    page17[0] = 0x99;
    page17[1..17].copy_from_slice(b"written-by-as-b!");
    write_bytes(&src.mm, as_b, shared_va + 17 * PAGE_SIZE_U64, &page17);
    expected[17 * PAGE_SIZE..18 * PAGE_SIZE].copy_from_slice(&page17);

    counting.reset_counts();
    let delta_as_b = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_delta(job(912), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(delta_as_b.stats.clean_pages_reused, (num_pages - 1) as u64);
    assert_eq!(delta_as_b.stats.dirty_pages_scanned, 1);
    assert_eq!(delta_as_b.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert!(
        counting.bytes_read() <= 2 * PAGE_SIZE_U64,
        "one-page delta read {} B (expected proportional to 1 page)",
        counting.bytes_read()
    );
    assert!(
        counting.bytes_written() <= 4 * PAGE_SIZE_U64,
        "one-page delta wrote {} B (expected proportional to 1 page)",
        counting.bytes_written()
    );

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &delta_as_b.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    let rb = res.restored_spaces[1].1;
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, rb, shared_va, expected.len()), expected);
    teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);

    // 3. Write one page directly through `ExtentPool::copy_to_guest`.
    let page42_va = shared_va + 42 * PAGE_SIZE_U64;
    let runs = src
        .mm
        .resident_runs_in_range(as_a, page42_va, page42_va + PAGE_SIZE_U64)
        .unwrap();
    let slice = runs[0].1;
    let mut page42 = [0u8; PAGE_SIZE];
    page42[0] = 0xA4;
    page42[1..18].copy_from_slice(b"via-copy-to-guest");
    src.pool
        .copy_to_guest(slice.extent, slice.byte_offset(), &page42)
        .unwrap();
    expected[42 * PAGE_SIZE..43 * PAGE_SIZE].copy_from_slice(&page42);

    counting.reset_counts();
    let delta_direct = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_delta(job(913), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(
        delta_direct.stats.clean_pages_reused,
        (num_pages - 1) as u64
    );
    assert_eq!(delta_direct.stats.dirty_pages_scanned, 1);
    assert_eq!(delta_direct.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert!(
        counting.bytes_read() <= 2 * PAGE_SIZE_U64,
        "copy_to_guest delta read {} B",
        counting.bytes_read()
    );
    assert!(
        counting.bytes_written() <= 4 * PAGE_SIZE_U64,
        "copy_to_guest delta wrote {} B",
        counting.bytes_written()
    );

    let (dst2, dst2_thread, res2) =
        restore_sandbox(&store, &delta_direct.manifest_id, RestoreOptions::resume(1));
    let ra2 = res2.restored_spaces[0].1;
    let rb2 = res2.restored_spaces[1].1;
    assert_eq!(
        read_bytes(&dst2.mm, ra2, shared_va, expected.len()),
        expected
    );
    assert_eq!(
        read_bytes(&dst2.mm, rb2, shared_va, expected.len()),
        expected
    );

    teardown_sandbox(dst2, &dst2_thread, &[rb2, ra2], &[]);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn restore_leaves_shared_anon_clean_so_first_post_restore_delta_reads_only_written_page() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2200_0000u64;
    let num_pages = 64usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = fill_pattern_pages(num_pages, 0x52);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let full = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(920), HostArch::Arm64),
        &mut lineage,
    );
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);

    // Restore into a fresh sandbox, write one page, and take the first post-restore delta.
    let (mid, mid_thread, mut mid_res) =
        restore_sandbox(&store, &full.manifest_id, RestoreOptions::resume(1));
    let ma = mid_res.restored_spaces[0].1;
    let mb = mid_res.restored_spaces[1].1;

    let mut page23 = [0u8; PAGE_SIZE];
    page23[0] = 0xCC;
    page23[1..21].copy_from_slice(b"post-restore-page-23");
    write_bytes(&mid.mm, mb, shared_va + 23 * PAGE_SIZE_U64, &page23);
    expected[23 * PAGE_SIZE..24 * PAGE_SIZE].copy_from_slice(&page23);

    counting.reset_counts();
    let post_delta = capture_spaces(
        &mid,
        &store,
        &[(1, ma), (2, mb)],
        CaptureOptions::durable_delta(job(921), HostArch::Arm64),
        &mut mid_res.lineage,
    );
    assert_eq!(post_delta.stats.clean_pages_reused, (num_pages - 1) as u64);
    assert_eq!(post_delta.stats.dirty_pages_scanned, 1);
    assert_eq!(post_delta.stats.memory_data_bytes_written, PAGE_SIZE_U64);
    assert!(
        counting.bytes_read() <= 2 * PAGE_SIZE_U64,
        "first post-restore delta read {} B (expected proportional to 1 page)",
        counting.bytes_read()
    );
    assert!(
        counting.bytes_written() <= 4 * PAGE_SIZE_U64,
        "first post-restore delta wrote {} B (expected proportional to 1 page)",
        counting.bytes_written()
    );
    teardown_sandbox(mid, &mid_thread, &[mb, ma], &[]);

    // Restore again and verify every page and sharing across both address spaces.
    let (dst, dst_thread, dst_res) =
        restore_sandbox(&store, &post_delta.manifest_id, RestoreOptions::resume(1));
    let da = dst_res.restored_spaces[0].1;
    let db = dst_res.restored_spaces[1].1;
    assert_eq!(read_bytes(&dst.mm, da, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, db, shared_va, expected.len()), expected);
    write_bytes(&dst.mm, da, shared_va, b"shared-check");
    assert_eq!(read_bytes(&dst.mm, db, shared_va, 12), b"shared-check");
    teardown_sandbox(dst, &dst_thread, &[db, da], &[]);
}

#[test]
fn abandoned_and_failed_live_deltas_preserve_shared_anon_dirty_bits() {
    ensure_host();
    let counting = Arc::new(CountingStore::new());
    let store: Arc<dyn BlobStore> = counting.clone();

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2300_0000u64;
    let num_pages = 16usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected = fill_pattern_pages(num_pages, 0x63);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &[(1, as_a), (2, as_b)],
        CaptureOptions::durable_full(job(930), HostArch::Arm64),
        &mut lineage,
    );

    // Mutate page 5 before the abandoned deltas.
    let mut page5 = [0u8; PAGE_SIZE];
    page5[0] = 0xD5;
    page5[1..18].copy_from_slice(b"must-not-be-lost!");
    write_bytes(&src.mm, as_b, shared_va + 5 * PAGE_SIZE_U64, &page5);
    expected[5 * PAGE_SIZE..6 * PAGE_SIZE].copy_from_slice(&page5);

    let runs = src
        .mm
        .resident_runs_in_range(as_a, shared_va, shared_va + map_len)
        .unwrap();
    let slice = runs[0].1;
    assert!(src.pool.is_page_dirty(slice.extent, slice.start_page + 5));

    let spaces = [(1u64, as_a), (2u64, as_b)];
    let input = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };

    // 1. Dropped before commit.
    let dropped_frozen = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(job(931), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();
    drop(dropped_frozen);
    assert!(
        src.pool.is_page_dirty(slice.extent, slice.start_page + 5),
        "dropping uncommitted live delta must restore shared-anon dirty bit"
    );

    // 2. Commit fails on store error.
    counting.reset_counts();
    counting.fail_put_on.store(1, Ordering::Relaxed);
    let failing_frozen = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(job(932), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();
    let err = failing_frozen
        .commit_to_store(&store)
        .expect_err("expected commit failure");
    assert!(matches!(err, SnapshotError::Blob(_)));
    assert!(
        src.pool.is_page_dirty(slice.extent, slice.start_page + 5),
        "failed live delta commit must restore shared-anon dirty bit"
    );

    // 3. Good delta captures page 5 and restores it cleanly.
    counting.reset_counts();
    let good_delta = capture_spaces(
        &src,
        &store,
        &spaces,
        CaptureOptions::durable_delta(job(933), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(good_delta.stats.clean_pages_reused, (num_pages - 1) as u64);
    assert_eq!(good_delta.stats.dirty_pages_scanned, 1);
    assert_eq!(good_delta.stats.memory_data_bytes_written, PAGE_SIZE_U64);

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &good_delta.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    let rb = res.restored_spaces[1].1;
    assert_eq!(read_bytes(&dst.mm, ra, shared_va, expected.len()), expected);
    assert_eq!(read_bytes(&dst.mm, rb, shared_va, expected.len()), expected);

    teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

#[test]
fn post_stop_write_before_commit_is_excluded_from_live_delta_and_present_in_next() {
    ensure_host();
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());

    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let shared_va = 0x2400_0000u64;
    let num_pages = 16usize;
    let map_len = (num_pages as u64) * PAGE_SIZE_U64;
    let rw = Prot::READ.union(Prot::WRITE);

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            shared_va,
            map_len,
            rw,
            MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    let mut expected_snap2 = fill_pattern_pages(num_pages, 0x74);
    for p in 0..num_pages {
        write_bytes(
            &src.mm,
            as_a,
            shared_va + (p as u64) * PAGE_SIZE_U64,
            &expected_snap2[p * PAGE_SIZE..(p + 1) * PAGE_SIZE],
        );
    }
    let as_b = src.mm.fork_cow(&thread, as_a).unwrap();
    let spaces = [(1u64, as_a), (2u64, as_b)];

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &spaces,
        CaptureOptions::durable_full(job(940), HostArch::Arm64),
        &mut lineage,
    );

    // Write page 2 BEFORE the stop of delta 2.
    let mut page2_before = [0u8; PAGE_SIZE];
    page2_before[0] = 0xB2;
    page2_before[1..18].copy_from_slice(b"snap2-before-stop");
    write_bytes(&src.mm, as_b, shared_va + 2 * PAGE_SIZE_U64, &page2_before);
    expected_snap2[2 * PAGE_SIZE..3 * PAGE_SIZE].copy_from_slice(&page2_before);

    let input = CaptureInput {
        quiescence: &src.quiescence,
        stw: &src.stw,
        tasks: &src.tasks,
        clock_rebase: Some(&src.clocks),
        mm: Some(&src.mm),
        address_spaces: &spaces,
        file_contents: &[],
        tables: &[],
        secrets_provider: None,
    };
    let frozen2 = SnapshotEngine::prepare_snapshot_stw(
        &input,
        CaptureOptions::durable_delta(job(941), HostArch::Arm64),
        &lineage,
        |_| {},
    )
    .unwrap();

    // After STW resumed and BEFORE delta 2 commits, overwrite both the dirty page (2)
    // and a previously clean page (9).
    let mut expected_snap3 = expected_snap2.clone();
    let mut page2_after = [0u8; PAGE_SIZE];
    page2_after[0] = 0xC2;
    page2_after[1..17].copy_from_slice(b"snap3-after-stop");
    write_bytes(&src.mm, as_a, shared_va + 2 * PAGE_SIZE_U64, &page2_after);
    expected_snap3[2 * PAGE_SIZE..3 * PAGE_SIZE].copy_from_slice(&page2_after);

    let mut page9_after = [0u8; PAGE_SIZE];
    page9_after[0] = 0xC9;
    page9_after[1..21].copy_from_slice(b"snap3-page-9-mutated");
    write_bytes(&src.mm, as_b, shared_va + 9 * PAGE_SIZE_U64, &page9_after);
    expected_snap3[9 * PAGE_SIZE..10 * PAGE_SIZE].copy_from_slice(&page9_after);

    // Commit delta 2 and verify it captured ONLY the pre-stop state.
    let snap2 = frozen2.commit_to_store(&store).unwrap();
    lineage = snap2.lineage.clone();
    {
        let (dst, dst_thread, res) =
            restore_sandbox(&store, &snap2.manifest_id, RestoreOptions::resume(1));
        let ra = res.restored_spaces[0].1;
        let rb = res.restored_spaces[1].1;
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, expected_snap2.len()),
            expected_snap2,
            "delta 2 must not include post-stop writes"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, expected_snap2.len()),
            expected_snap2,
            "delta 2 as_b must not include post-stop writes"
        );
        teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    }

    // Delta 3 must include both post-stop writes (page 2 and page 9).
    let snap3 = capture_spaces(
        &src,
        &store,
        &spaces,
        CaptureOptions::durable_delta(job(942), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(snap3.stats.clean_pages_reused, (num_pages - 2) as u64);
    assert_eq!(snap3.stats.dirty_pages_scanned, 2);
    {
        let (dst, dst_thread, res) =
            restore_sandbox(&store, &snap3.manifest_id, RestoreOptions::resume(1));
        let ra = res.restored_spaces[0].1;
        let rb = res.restored_spaces[1].1;
        assert_eq!(
            read_bytes(&dst.mm, ra, shared_va, expected_snap3.len()),
            expected_snap3,
            "delta 3 must include both post-stop writes"
        );
        assert_eq!(
            read_bytes(&dst.mm, rb, shared_va, expected_snap3.len()),
            expected_snap3,
            "delta 3 as_b must include both post-stop writes"
        );
        teardown_sandbox(dst, &dst_thread, &[rb, ra], &[]);
    }

    teardown_sandbox(src, &thread, &[as_b, as_a], &[]);
}

/// A page whose backing was replaced by a fresh, never-written extent has a clear dirty
/// bit and a clean-page record from the earlier snapshot. The record names another
/// extent, so the delta must read the page and not reuse the record.
#[test]
fn delta_does_not_reuse_the_record_of_a_page_whose_extent_was_replaced() {
    let store: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let src = TestSandbox::new();
    let thread = src.quiescence.register();
    let as_a = src.mm.create_address_space(&thread).unwrap();
    let va = 0x2300_0000u64;
    let page_run = |sb: &TestSandbox| {
        let runs = sb
            .mm
            .resident_runs_in_range(as_a, va, va + PAGE_SIZE_U64)
            .unwrap();
        assert_eq!(runs.len(), 1, "page is not resident: {runs:?}");
        runs[0].1
    };

    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va,
            PAGE_SIZE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    write_bytes(&src.mm, as_a, va, &[0x5A; PAGE_SIZE]);
    let old = page_run(&src);

    let mut lineage = SnapshotLineage::new();
    let _full = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_full(job(960), HostArch::Arm64),
        &mut lineage,
    );

    // A read fault in a read-only mapping brings in a zero page without marking it dirty.
    src.mm.munmap(&thread, as_a, va, PAGE_SIZE_U64).unwrap();
    src.mm
        .mmap_anonymous(
            &thread,
            as_a,
            va,
            PAGE_SIZE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
    src.mm.handle_fault(as_a, va, Access::READ).unwrap();
    let new = page_run(&src);
    assert_ne!(new.extent, old.extent);
    assert!(!src.pool.is_page_dirty(new.extent, new.start_page));

    let delta = capture_spaces(
        &src,
        &store,
        &[(1, as_a)],
        CaptureOptions::durable_delta(job(961), HostArch::Arm64),
        &mut lineage,
    );
    assert_eq!(delta.stats.clean_pages_reused, 0);

    let (dst, dst_thread, res) =
        restore_sandbox(&store, &delta.manifest_id, RestoreOptions::resume(1));
    let ra = res.restored_spaces[0].1;
    assert_eq!(read_bytes(&dst.mm, ra, va, PAGE_SIZE), vec![0u8; PAGE_SIZE]);
    teardown_sandbox(dst, &dst_thread, &[ra], &res.lazy_backing_files);
    teardown_sandbox(src, &thread, &[as_a], &[]);
}
