//! Shared test host, platform, and VFS fixture helpers for ExtentFs, ProcFs,
//! SysFs, and CgroupFs integration tests.

#![allow(dead_code)]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform, PlatformCaps,
    PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, StandaloneFileContentHost, Vfs};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;

pub const PAGE_U64: u64 = PAGE_SIZE as u64;

// ---------------------------------------------------------------------------
// 100% safe Rule-H1 `TestHost` + `TestPlatform` for F2 + F3 integration
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
struct AtomicPage([AtomicU8; PAGE_SIZE]);

impl AtomicPage {
    fn new_zeroed() -> Self {
        Self([const { AtomicU8::new(0) }; PAGE_SIZE])
    }
}

pub struct FsM2TestHost {
    next_region_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Arc<Vec<AtomicPage>>>>,
    start: Instant,
    base_monotonic_ns: u64,
    realtime_ns: AtomicU64,
}

impl FsM2TestHost {
    fn new() -> Self {
        Self {
            next_region_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
            base_monotonic_ns: 100_000_000_000,
            realtime_ns: AtomicU64::new(1_700_000_000_000_000_000),
        }
    }
}

impl Host for FsM2TestHost {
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
        self.regions.lock().unwrap().insert(id, arc);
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
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Err(HostError::Unsupported)
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        bitmap_out.fill(0);
        Ok(0)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i.wrapping_mul(31).wrapping_add(7)) as u8;
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        let elapsed = u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.base_monotonic_ns.saturating_add(elapsed)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.realtime_ns.load(Ordering::Acquire)
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

static TEST_HOST: OnceLock<FsM2TestHost> = OnceLock::new();

pub fn test_host() -> &'static FsM2TestHost {
    let h = TEST_HOST.get_or_init(FsM2TestHost::new);
    let _ = init_host(h);
    h
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MappedPage {
    pub region: RegionId,
    pub offset: u64,
    pub prot: Prot,
}

pub struct TestPlatform {
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, MappedPage>>>>,
}

impl TestPlatform {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
        })
    }

    pub fn lookup_page(&self, space: SpaceId, page_va: u64) -> Option<MappedPage> {
        let map = self.spaces.read().unwrap();
        map.get(&space)?.read().unwrap().get(&page_va).copied()
    }
}

impl Platform for TestPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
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
        let MapSource::Extents(run) = src else {
            return Err(PlatformError::Unsupported);
        };
        let spaces = self.spaces.read().unwrap();
        let mut pages = spaces
            .get(&space)
            .ok_or(PlatformError::InvalidArgument)?
            .write()
            .unwrap();
        let count = at.len / PAGE_U64;
        for i in 0..count {
            pages.insert(
                at.start + i * PAGE_U64,
                MappedPage {
                    region: run.region,
                    offset: run.offset + i * PAGE_U64,
                    prot,
                },
            );
        }
        Ok(())
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let mut pages = spaces
            .get(&space)
            .ok_or(PlatformError::InvalidArgument)?
            .write()
            .unwrap();
        let count = at.len / PAGE_U64;
        for i in 0..count {
            if let Some(p) = pages.get_mut(&(at.start + i * PAGE_U64)) {
                p.prot = prot;
            }
        }
        Ok(())
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let spaces = self.spaces.read().unwrap();
        let mut pages = spaces
            .get(&space)
            .ok_or(PlatformError::InvalidArgument)?
            .write()
            .unwrap();
        let count = at.len / PAGE_U64;
        for i in 0..count {
            pages.remove(&(at.start + i * PAGE_U64));
        }
        Ok(())
    }

    fn run(&self, _vcpu: VcpuId, _space: SpaceId, _regs: &mut Regs) -> Result<Exit, PlatformError> {
        Ok(Exit::Syscall)
    }

    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn get_fp_state(&self, _vcpu: VcpuId, buf: &mut [u8]) -> Result<(), PlatformError> {
        buf.fill(0);
        Ok(())
    }

    fn set_fp_state(&self, _vcpu: VcpuId, _buf: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

// ---------------------------------------------------------------------------
// Test fixture helpers
// ---------------------------------------------------------------------------

pub struct TestEnv {
    pub quiescence: Arc<QuiescenceDomain>,
    pub tasks: Arc<TaskTables>,
    pub vfs: Arc<Vfs>,
    pub thread: RegisteredThread,
    pub fs_ctx: Handle<FsContext>,
    pub fds: Arc<FdTable>,
}

impl TestEnv {
    pub fn new() -> Self {
        let _ = test_host();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("tasks"));
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("vfs");
        let thread = quiescence.register();
        let root_fs = MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .expect("root memfs");
        vfs.mount_root(&thread, root_fs.filesystem(), MountFlags::EMPTY)
            .expect("mount_root");
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).expect("fs_ctx");
        let fds = FdTable::new(1024);
        Self {
            quiescence,
            tasks,
            vfs,
            thread,
            fs_ctx,
            fds,
        }
    }

    pub fn read_to_string(&self, path: &[u8]) -> Result<String, Errno> {
        let bytes = self.read_all(path)?;
        Ok(String::from_utf8(bytes).expect("utf-8 file contents"))
    }

    pub fn read_all(&self, path: &[u8]) -> Result<Vec<u8>, Errno> {
        let fd = self.vfs.open(
            &self.thread,
            self.fs_ctx,
            &self.fds,
            path,
            OpenFlags::RDONLY,
            0,
        )?;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = self.vfs.read(&self.thread, &self.fds, fd, &mut buf)?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        self.vfs.close(&self.thread, &self.fds, fd)?;
        Ok(out)
    }

    pub fn write_all(&self, path: &[u8], data: &[u8]) -> Result<usize, Errno> {
        let fd = self.vfs.open(
            &self.thread,
            self.fs_ctx,
            &self.fds,
            path,
            OpenFlags::WRONLY,
            0,
        )?;
        let res = self.vfs.write(&self.thread, &self.fds, fd, data);
        let _ = self.vfs.close(&self.thread, &self.fds, fd);
        res
    }

    pub fn readdir_names(&self, path: &[u8]) -> Result<Vec<String>, Errno> {
        let fd = self.vfs.open(
            &self.thread,
            self.fs_ctx,
            &self.fds,
            path,
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )?;
        let entries = self.vfs.readdir(&self.thread, &self.fds, fd, 4096)?;
        self.vfs.close(&self.thread, &self.fds, fd)?;
        let mut names: Vec<String> = entries
            .into_iter()
            .map(|d| String::from_utf8(d.name).unwrap())
            .collect();
        names.sort();
        Ok(names)
    }
}

pub fn new_standalone_host() -> Arc<StandaloneFileContentHost> {
    let pool = Arc::new(ExtentPool::new());
    StandaloneFileContentHost::new(pool)
}
