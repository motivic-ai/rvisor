#![forbid(unsafe_code)]

//! Comprehensive tests for the remaining M2 `rvisor-kernel-fs` packages:
//! - **Package F2 (`ExtentFs`):** Read-only base image with writable extent-level copy-up
//!   overlay, image-local inode IDs (`1` = root), sparse holes, symlinks, hardlinks,
//!   100 MiB single-extent copy-up proof, metadata-only copy-up (0 data bytes copied),
//!   directory overlay & whiteouts (`unlink`, recreate, `rmdir -ENOTEMPTY`, opaque dir,
//!   `rename`), F3 `FileContent` + `MmManager` (`MAP_SHARED`/`MAP_PRIVATE` coherence and
//!   `truncate` synchronous invalidation / `SIGBUS`), side-by-side multi-image mount
//!   (Hazard A:F7.1), and cold dentry eviction under `FsBudget`.
//! - **Package W2 (`ProcFs` & `SysFs`):** `/proc/{cpuinfo,meminfo,uptime,version,stat,loadavg,mounts,filesystems}`,
//!   `/proc/self` dynamic TGID resolution, `/proc/<pid>/{stat (52 fields),status,comm,cmdline,exe,maps,fd/<n>,limits,mounts,cgroup,oom_score_adj}`,
//!   stale/reaped PID `-ENOENT` & bounded dentry/attr reclamation across high-churn processes,
//!   and `/sys/devices/system/cpu/{online,possible,present,cpu<N>/online}`, THP status, `/sys/fs/cgroup`.
//! - **Package W5 (`CgroupFs`):** Linux cgroup v2 files byte-for-byte compatible with
//!   `rvisor-guest`'s parsers (`cgroup.controllers`, `cgroup.subtree_control`, `cgroup.procs`,
//!   `memory.max`, `memory.current`, `memory.events`, `memory.pressure`, `cpu.max`, `pids.max`,
//!   `pids.current`), strict `-EINVAL` write validation, live `CgroupController` enforcement,
//!   and `memory.events` `AttrNotifier` + `epoll(EPOLLPRI)` wakeup and re-arm.

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, Host, HostError, HostRegion, MapSource, Platform,
    PlatformCaps, PlatformError, Prot, RegionId, SpaceId, VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_fs::{
    CgroupConfig, CgroupCpuMax, CgroupLimit, EPOLL_CTL_ADD, EPOLLPRI, EpollEvent, EpollWaitOutcome,
    ExtentFsConfig, FdTable, FileContentHost, FsBudget, ImageBlobId, ImageExtentDesc, MemFs,
    MemoryEventKind, MemoryImageBuilder, MemoryPressure, MemoryPressureLine, MountFlags, OpenFlags,
    ProcArch, ProcFsConfig, ProcLimits, ProcRlimit, ProcVmaInfo, PtyIoctl, S_ALLPERMS, S_IFDIR,
    S_IFLNK, S_IFMT, S_IFREG, SeekFrom, StandaloneFileContentHost, SysFsConfig, UtimeSpec, Vfs,
    with_proc_tgid,
};
use rvisor_kernel_mm::{FaultError, MmConfig, MmManager};
use rvisor_kernel_table::{
    DeferredList, Handle, QuiescenceDomain, RegisteredThread, TableSet, held_lock_count,
};
use rvisor_kernel_task::{
    ClockId, Deadline, ExitStatus, ForkOptions, TaskHandleSet, TaskTables, ThreadCloneOptions,
    WNOHANG,
};

const PAGE_U64: u64 = PAGE_SIZE as u64;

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

struct FsM2TestHost {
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

fn test_host() -> &'static FsM2TestHost {
    let h = TEST_HOST.get_or_init(FsM2TestHost::new);
    let _ = init_host(h);
    h
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct MappedPage {
    region: RegionId,
    offset: u64,
    prot: Prot,
}

struct TestPlatform {
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, RwLock<BTreeMap<u64, MappedPage>>>>,
}

impl TestPlatform {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
        })
    }

    fn lookup_page(&self, space: SpaceId, page_va: u64) -> Option<MappedPage> {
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

struct TestEnv {
    quiescence: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    vfs: Arc<Vfs>,
    thread: RegisteredThread,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
}

impl TestEnv {
    fn new() -> Self {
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

    fn read_to_string(&self, path: &[u8]) -> Result<String, Errno> {
        let bytes = self.read_all(path)?;
        Ok(String::from_utf8(bytes).expect("utf-8 file contents"))
    }

    fn read_all(&self, path: &[u8]) -> Result<Vec<u8>, Errno> {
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

    fn write_all(&self, path: &[u8], data: &[u8]) -> Result<usize, Errno> {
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

    fn readdir_names(&self, path: &[u8]) -> Result<Vec<String>, Errno> {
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

fn new_standalone_host() -> Arc<StandaloneFileContentHost> {
    let pool = Arc::new(ExtentPool::new());
    StandaloneFileContentHost::new(pool)
}

// ---------------------------------------------------------------------------
// F2: ExtentFs tests
// ---------------------------------------------------------------------------

#[test]
fn extentfs_readonly_reads_sparse_holes_symlinks_hardlinks_and_readdir() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    let etc = b.add_dir(1, b"etc", 0o755);
    let hello_ino = b.add_file(etc, b"hello.txt", 0o644, b"hello extentfs\n");
    b.set_inode_attrs(hello_ino, 1000, 1000, 0);
    b.add_hardlink(etc, b"hello_link.txt", hello_ino);
    b.add_symlink(1, b"latest", b"etc/hello.txt");

    // Sparse file: 4 KiB data @ offset 0, 16 KiB zero hole @ 4..20 KiB, 4 KiB data @ 20..24 KiB.
    let blob_a = b.add_blob(vec![0xAB; PAGE_SIZE]);
    let blob_b = b.add_blob(vec![0xCD; PAGE_SIZE]);
    b.add_file_with_extents(
        1,
        b"sparse.bin",
        0o644,
        6 * PAGE_U64,
        vec![
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: blob_a,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: 5 * PAGE_U64,
                len: PAGE_U64,
                blob_id: blob_b,
                blob_offset: 0,
            },
        ],
    );
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img",
            image,
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Regular read + symlink follow + readlink.
    assert_eq!(
        env.read_to_string(b"/img/etc/hello.txt").unwrap(),
        "hello extentfs\n"
    );
    assert_eq!(
        env.read_to_string(b"/img/latest").unwrap(),
        "hello extentfs\n"
    );
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/img/latest")
            .unwrap(),
        b"etc/hello.txt"
    );

    // Hardlink shares exact image-local inode ID and nlink == 2.
    let st1 = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img/etc/hello.txt")
        .unwrap();
    let st2 = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img/etc/hello_link.txt")
        .unwrap();
    assert_eq!(st1.ino, st2.ino);
    assert_eq!(st1.nlink, 2);
    assert_eq!(st1.uid, 1000);
    assert_eq!(st1.gid, 1000);

    // Sparse file reads data at start/end and pure zeroes across the 16 KiB hole.
    let sparse = env.read_all(b"/img/sparse.bin").unwrap();
    assert_eq!(sparse.len(), 6 * PAGE_SIZE);
    assert!(sparse[..PAGE_SIZE].iter().all(|&x| x == 0xAB));
    assert!(sparse[PAGE_SIZE..5 * PAGE_SIZE].iter().all(|&x| x == 0));
    assert!(sparse[5 * PAGE_SIZE..].iter().all(|&x| x == 0xCD));

    // Readdir sees merged entries.
    assert_eq!(
        env.readdir_names(b"/img").unwrap(),
        vec![".", "..", "etc", "latest", "sparse.bin"]
    );
    assert_eq!(
        env.readdir_names(b"/img/etc").unwrap(),
        vec![".", "..", "hello.txt", "hello_link.txt"]
    );

    // Zero copy-ups occurred during read-only operations!
    let stats = efs.stats();
    assert_eq!(stats.metadata_copyups, 0);
    assert_eq!(stats.data_extents_copied_up, 0);
    assert_eq!(stats.data_bytes_copied_up, 0);
    assert_eq!(stats.whiteouts_created, 0);
    assert!(stats.base_bytes_read >= 2 * PAGE_U64);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_100mib_single_extent_copyup_proof() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/big", 0o755)
        .unwrap();

    // Construct a 100 MiB file composed of 50 x 2 MiB extents (distinct byte stamp per extent!).
    const EXTENT_SIZE: u64 = 2 * 1024 * 1024;
    const NUM_EXTENTS: u64 = 50;
    const FILE_SIZE: u64 = EXTENT_SIZE * NUM_EXTENTS; // 100 MiB

    // Use a single 2 MiB + 64-byte striped blob so every extent has a unique deterministic
    // byte value (extent_idx as u8) without allocating 100 MiB of host RAM in tests:
    // Actually 50 distinct 2 MiB blobs is only 100 MiB, OR even cleaner:
    // create 50 distinct extents where each extent is 2 MiB backed by 50 small or distinct
    // blobs? Wait: `ImageExtentDesc` takes `len = 2 MiB` referencing a `blob_id` of length 2 MiB.
    // Let's allocate 10 distinct 2 MiB pattern blobs (only 20 MiB total RAM) reused across the
    // 50 extents (`blob_ids[i % 10]`), so every extent is a genuine 2 MiB extent and total test
    // RAM stays tiny (~20 MiB)!
    let mut b = MemoryImageBuilder::new();
    let mut blobs: Vec<ImageBlobId> = Vec::new();
    for pat in 0..10u8 {
        blobs.push(b.add_blob(vec![0x10 + pat; EXTENT_SIZE as usize]));
    }
    let mut extents = Vec::with_capacity(NUM_EXTENTS as usize);
    for i in 0..NUM_EXTENTS {
        extents.push(ImageExtentDesc {
            file_offset: i * EXTENT_SIZE,
            len: EXTENT_SIZE,
            blob_id: blobs[(i % 10) as usize],
            blob_offset: 0,
        });
    }
    b.add_file_with_extents(1, b"dataset.bin", 0o644, FILE_SIZE, extents);
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/big",
            image,
            host,
            ExtentFsConfig {
                max_copyup_extent_size: EXTENT_SIZE,
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/big/dataset.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let st = env.vfs.fstat(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(st.size, FILE_SIZE);

    // Read samples from extent 0, extent 25, and extent 49 -> zero copy-ups!
    let mut sample = [0u8; PAGE_SIZE];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x10));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 25 * EXTENT_SIZE, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x15));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 49 * EXTENT_SIZE, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x19));
    assert_eq!(efs.stats().data_extents_copied_up, 0);
    assert_eq!(efs.stats().data_bytes_copied_up, 0);

    // Overwrite ONLY 4 KiB in the middle of extent #25 inside the 100 MiB file!
    let patch_offset = 25 * EXTENT_SIZE + 16 * 1024;
    let patch = vec![0xEE; PAGE_SIZE];
    let n = env
        .vfs
        .pwrite(&env.thread, &env.fds, fd, patch_offset, &patch)
        .unwrap();
    assert_eq!(n, PAGE_SIZE);

    // MATHEMATICAL PROOF: EXACTLY 1 extent (2 MiB) copied up, NOT 50 extents / 100 MiB!
    let stats_after_first = efs.stats();
    assert_eq!(stats_after_first.data_extents_copied_up, 1);
    assert_eq!(stats_after_first.data_bytes_copied_up, EXTENT_SIZE);
    assert_eq!(stats_after_first.metadata_copyups, 0);

    // Verify patched 4 KiB, surrounding bytes in extent #25, and untouched extents #0 and #49.
    env.vfs
        .pread(&env.thread, &env.fds, fd, patch_offset, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0xEE));
    env.vfs
        .pread(
            &env.thread,
            &env.fds,
            fd,
            patch_offset - PAGE_U64,
            &mut sample,
        )
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x15));
    env.vfs
        .pread(
            &env.thread,
            &env.fds,
            fd,
            patch_offset + PAGE_U64,
            &mut sample,
        )
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x15));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x10));
    env.vfs
        .pread(&env.thread, &env.fds, fd, 49 * EXTENT_SIZE, &mut sample)
        .unwrap();
    assert!(sample.iter().all(|&x| x == 0x19));

    // Second write inside the ALREADY copied-up extent #25 must NOT trigger another copy-up!
    let patch2 = vec![0x77; PAGE_SIZE];
    env.vfs
        .pwrite(
            &env.thread,
            &env.fds,
            fd,
            25 * EXTENT_SIZE + 64 * 1024,
            &patch2,
        )
        .unwrap();
    let stats_after_second = efs.stats();
    assert_eq!(stats_after_second.data_extents_copied_up, 1);
    assert_eq!(stats_after_second.data_bytes_copied_up, EXTENT_SIZE);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_metadata_only_copyup_zero_data_bytes() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/meta", 0o755)
        .unwrap();

    const FILE_SIZE: u64 = 100 * 1024 * 1024;
    let mut b = MemoryImageBuilder::new();
    let blob = b.add_blob(vec![0x42; 64 * 1024]);
    b.add_file_with_extents(
        1,
        b"huge.bin",
        0o644,
        FILE_SIZE,
        vec![ImageExtentDesc {
            file_offset: 0,
            len: 64 * 1024,
            blob_id: blob,
            blob_offset: 0,
        }],
    );
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/meta",
            image,
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Perform chmod, chown, and utimens on the 100 MiB base file.
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/meta/huge.bin", 0o750)
        .unwrap();
    env.vfs
        .chown(
            &env.thread,
            env.fs_ctx,
            b"/meta/huge.bin",
            Some(1001),
            Some(2002),
            true,
        )
        .unwrap();
    env.vfs
        .utimens(
            &env.thread,
            env.fs_ctx,
            b"/meta/huge.bin",
            UtimeSpec::Set(123_456_789),
            UtimeSpec::Set(987_654_321),
            true,
        )
        .unwrap();

    let st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/meta/huge.bin")
        .unwrap();
    assert_eq!(st.mode & S_ALLPERMS, 0o750);
    assert_eq!(st.uid, 1001);
    assert_eq!(st.gid, 2002);
    assert_eq!(st.atime_ns, 123_456_789);
    assert_eq!(st.mtime_ns, 987_654_321);
    assert_eq!(st.size, FILE_SIZE);

    // Proof: metadata-only copy-up copied ZERO data bytes and ZERO data extents!
    let stats = efs.stats();
    assert_eq!(stats.metadata_copyups, 1);
    assert_eq!(stats.data_extents_copied_up, 0);
    assert_eq!(stats.data_bytes_copied_up, 0);
    assert_eq!(stats.base_bytes_read, 0);

    // Reading base data still works cleanly without data copy-up.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/meta/huge.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut buf = [0u8; 16];
    assert_eq!(
        env.vfs.read(&env.thread, &env.fds, fd, &mut buf).unwrap(),
        16
    );
    assert!(buf.iter().all(|&x| x == 0x42));
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 0);
}

#[test]
fn extentfs_directory_overlay_whiteouts_rmdir_and_rename() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/ov", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"base_a.txt", 0o644, b"original-a");
    b.add_file(1, b"base_b.txt", 0o644, b"original-b");
    let sub = b.add_dir(1, b"sub", 0o755);
    b.add_file(sub, b"child.txt", 0o644, b"sub-child");
    let image = b.build();

    let host = new_standalone_host();
    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/ov",
            image,
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Create a new overlay file in root.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/ov/new.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd, b"overlay-new")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(env.read_to_string(b"/ov/new.txt").unwrap(), "overlay-new");

    // Unlink base_a.txt -> creates whiteout and hides it from lookup and readdir.
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
        .unwrap();
    assert!(efs.has_whiteout(1, b"base_a.txt"));
    assert_eq!(efs.stats().whiteouts_created, 1);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.readdir_names(b"/ov").unwrap(),
        vec![".", "..", "base_b.txt", "new.txt", "sub"]
    );

    // Recreate base_a.txt -> clears whiteout and produces a fresh empty overlay file.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/ov/base_a.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    assert!(!efs.has_whiteout(1, b"base_a.txt"));
    env.vfs
        .write(&env.thread, &env.fds, fd, b"recreated")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(env.read_to_string(b"/ov/base_a.txt").unwrap(), "recreated");

    // Unlinking recreated base_a.txt MUST re-install whiteout so original base never resurrects!
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
        .unwrap();
    assert!(efs.has_whiteout(1, b"base_a.txt"));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/base_a.txt")
            .unwrap_err(),
        Errno::ENOENT
    );

    // `rmdir` on base dir `/ov/sub` with un-cached base child MUST fail with `-ENOTEMPTY`!
    assert_eq!(
        env.vfs
            .rmdir(&env.thread, env.fs_ctx, b"/ov/sub")
            .unwrap_err(),
        Errno::ENOTEMPTY
    );
    // Unlink the base child, then `rmdir` succeeds!
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/ov/sub/child.txt")
        .unwrap();
    env.vfs.rmdir(&env.thread, env.fs_ctx, b"/ov/sub").unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/sub")
            .unwrap_err(),
        Errno::ENOENT
    );
    // Recreating `/ov/sub` produces an opaque empty overlay directory!
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/ov/sub", 0o755)
        .unwrap();
    assert_eq!(env.readdir_names(b"/ov/sub").unwrap(), vec![".", ".."]);
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/sub/child.txt")
            .unwrap_err(),
        Errno::ENOENT
    );

    // Rename base_b.txt over new.txt, verify whiteout on source and content at destination.
    env.vfs
        .rename(
            &env.thread,
            env.fs_ctx,
            b"/ov/base_b.txt",
            b"/ov/new.txt",
            0,
        )
        .unwrap();
    assert!(efs.has_whiteout(1, b"base_b.txt"));
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov/base_b.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(env.read_to_string(b"/ov/new.txt").unwrap(), "original-b");

    // Rename a base directory itself!
    let mut b2 = MemoryImageBuilder::new();
    let d1 = b2.add_dir(1, b"dir1", 0o755);
    b2.add_file(d1, b"inner.txt", 0o644, b"moved-dir-file");
    b2.add_dir(1, b"dest", 0o755);
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/ov2", 0o755)
        .unwrap();
    let _efs2 = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/ov2",
            b2.build(),
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    env.vfs
        .rename(
            &env.thread,
            env.fs_ctx,
            b"/ov2/dir1",
            b"/ov2/dest/dir1_moved",
            0,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/ov2/dir1")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.read_to_string(b"/ov2/dest/dir1_moved/inner.txt")
            .unwrap(),
        "moved-dir-file"
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_f3_file_content_mmap_coherence_and_truncate_sigbus() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/mm", 0o755)
        .unwrap();

    // Wire ExtentFs directly to a real F3 `MmManager<TestPlatform>`.
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );

    // Base image with a 3-page regular file (single 12 KiB extent).
    let mut initial = vec![0u8; 3 * PAGE_SIZE];
    initial[..PAGE_SIZE].fill(0x11);
    initial[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    initial[2 * PAGE_SIZE..].fill(0x33);

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"mapped.bin", 0o644, &initial);
    let image = b.build();

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/mm",
            image,
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
            ExtentFsConfig::default(),
        )
        .unwrap();

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm/mapped.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("ExtentFs regular file must expose Handle<FileContent>");

    let as_h = mm.create_address_space(&env.thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    let rw = Prot(Prot::READ.0 | Prot::WRITE.0);
    let shared_va = mm
        .mmap_file(&env.thread, as_h, 0, 3 * PAGE_U64, rw, MAP_SHARED, fc, 0)
        .unwrap();
    let priv_va = mm
        .mmap_file(&env.thread, as_h, 0, 3 * PAGE_U64, rw, MAP_PRIVATE, fc, 0)
        .unwrap();

    // 1. Read fault on MAP_SHARED page 0 reads base image lazily with 0 copy-ups.
    mm.handle_fault(as_h, shared_va, Access::READ).unwrap();
    let mut page0 = [0u8; 16];
    mm.copy_in(as_h, shared_va, &mut page0).unwrap();
    assert!(page0.iter().all(|&x| x == 0x11));
    assert_eq!(efs.stats().data_extents_copied_up, 0);

    // 2. Private write fault on MAP_PRIVATE page 0 COW-isolates it.
    mm.handle_fault(as_h, priv_va, Access::WRITE).unwrap();
    mm.copy_out(as_h, priv_va, &[0x99; 16]).unwrap();

    // 3. Shared write via MAP_SHARED on page 1 -> visible to Vfs::pread!
    mm.handle_fault(as_h, shared_va + PAGE_U64, Access::WRITE)
        .unwrap();
    mm.copy_out(as_h, shared_va + PAGE_U64, &[0x55; 16])
        .unwrap();
    let mut pread_buf = [0u8; 16];
    env.vfs
        .pread(&env.thread, &env.fds, fd, PAGE_U64, &mut pread_buf)
        .unwrap();
    assert!(pread_buf.iter().all(|&x| x == 0x55));

    // 4. Vfs::pwrite into page 0 -> triggers extent copy-up while PRESERVING MAP_SHARED's
    //    dirty page 1 AND synchronously invalidating/updating MAP_SHARED page 0!
    env.vfs
        .pwrite(&env.thread, &env.fds, fd, 0, &[0x77; 16])
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 1);

    // MAP_SHARED sees page 0 = 0x77 AND page 1 STILL = 0x55!
    mm.handle_fault(as_h, shared_va, Access::READ).unwrap();
    mm.copy_in(as_h, shared_va, &mut page0).unwrap();
    assert!(page0.iter().all(|&x| x == 0x77));
    mm.handle_fault(as_h, shared_va + PAGE_U64, Access::READ)
        .unwrap();
    let mut page1 = [0u8; 16];
    mm.copy_in(as_h, shared_va + PAGE_U64, &mut page1).unwrap();
    assert!(page1.iter().all(|&x| x == 0x55));
    // MAP_PRIVATE page 0 remained isolated at 0x99.
    let mut priv_p0 = [0u8; 16];
    mm.copy_in(as_h, priv_va, &mut priv_p0).unwrap();
    assert!(priv_p0.iter().all(|&x| x == 0x99));

    // 5. Fault page 2, then Vfs::truncate down to 1 page -> synchronous PTE unmap + SIGBUS!
    mm.handle_fault(as_h, shared_va + 2 * PAGE_U64, Access::READ)
        .unwrap();
    assert!(
        platform
            .lookup_page(pspace, shared_va + 2 * PAGE_U64)
            .is_some()
    );

    env.vfs
        .truncate(&env.thread, env.fs_ctx, b"/mm/mapped.bin", PAGE_U64)
        .unwrap();
    assert_eq!(
        env.vfs.fstat(&env.thread, &env.fds, fd).unwrap().size,
        PAGE_U64
    );
    assert!(
        platform
            .lookup_page(pspace, shared_va + 2 * PAGE_U64)
            .is_none(),
        "truncate MUST synchronously unmap PTEs past new EOF"
    );
    let fault_err = mm
        .handle_fault(as_h, shared_va + 2 * PAGE_U64, Access::READ)
        .unwrap_err();
    assert!(
        matches!(fault_err, FaultError::SigBus { .. }),
        "expected SIGBUS past truncated EOF, got {fault_err:?}"
    );

    // 6. Newly created overlay file (`O_CREAT`) ALSO exposes a real Handle<FileContent>!
    let fd_new = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm/fresh.bin",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd_new, &[0xCC; PAGE_SIZE])
        .unwrap();
    let fc_new = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd_new)
        .unwrap()
        .expect("O_CREAT overlay file must have Handle<FileContent>");
    let fresh_va = mm
        .mmap_file(&env.thread, as_h, 0, PAGE_U64, rw, MAP_SHARED, fc_new, 0)
        .unwrap();
    mm.handle_fault(as_h, fresh_va, Access::READ).unwrap();
    let mut fresh_bytes = [0u8; 8];
    mm.copy_in(as_h, fresh_va, &mut fresh_bytes).unwrap();
    assert!(fresh_bytes.iter().all(|&x| x == 0xCC));

    // Clean teardown.
    env.vfs.close(&env.thread, &env.fds, fd_new).unwrap();
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    mm.destroy_address_space(&env.thread, as_h).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_multi_image_side_by_side_hazard_a_f7_1() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_a", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_b", 0o755)
        .unwrap();

    // Both images intentionally allocate identical image-local inode IDs: 1 (root), 2, 3!
    let mut ba = MemoryImageBuilder::new();
    let ino_a2 = ba.add_file(1, b"id.txt", 0o644, b"image-A-file-2");
    let ino_a3 = ba.add_file(1, b"only_a.txt", 0o644, b"only-in-A");

    let mut bb = MemoryImageBuilder::new();
    let ino_b2 = bb.add_file(1, b"id.txt", 0o644, b"image-B-file-2");
    let ino_b3 = bb.add_file(1, b"only_b.txt", 0o644, b"only-in-B");

    assert_eq!(ino_a2, ino_b2);
    assert_eq!(ino_a3, ino_b3);

    let host = new_standalone_host();
    let efs_a = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_a",
            ba.build(),
            Arc::clone(&host) as Arc<dyn FileContentHost>,
            ExtentFsConfig::default(),
        )
        .unwrap();
    let efs_b = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_b",
            bb.build(),
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Distinct `st_dev` per mount, identical image-local `st_ino` without any collision!
    let sta = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img_a/id.txt")
        .unwrap();
    let stb = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/img_b/id.txt")
        .unwrap();
    assert_ne!(sta.dev, stb.dev);
    assert_eq!(sta.ino, stb.ino);
    assert_eq!(
        env.read_to_string(b"/img_a/id.txt").unwrap(),
        "image-A-file-2"
    );
    assert_eq!(
        env.read_to_string(b"/img_b/id.txt").unwrap(),
        "image-B-file-2"
    );

    // Mutate and whiteout inside `/img_a` -> `/img_b` stays 100% untouched!
    env.write_all(b"/img_a/id.txt", b"mutated-A").unwrap();
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/img_a/only_a.txt")
        .unwrap();
    assert_eq!(efs_a.stats().data_extents_copied_up, 1);
    assert_eq!(efs_a.stats().whiteouts_created, 1);
    assert_eq!(efs_b.stats().data_extents_copied_up, 0);
    assert_eq!(efs_b.stats().whiteouts_created, 0);
    assert_eq!(
        env.read_to_string(b"/img_b/id.txt").unwrap(),
        "image-B-file-2"
    );
    assert_eq!(
        env.read_to_string(b"/img_b/only_b.txt").unwrap(),
        "only-in-B"
    );

    // Cleanly umount `/img_a` while `/img_b` continues working normally.
    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/img_a")
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/img_a/id.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.read_to_string(b"/img_b/id.txt").unwrap(),
        "image-B-file-2"
    );
}

#[test]
fn extentfs_dentry_eviction_and_cold_rewalk() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/evict", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    for i in 0..40u32 {
        let name = format!("f{i:02}.txt");
        let body = format!("payload-{i:02}");
        b.add_file(1, name.as_bytes(), 0o644, body.as_bytes());
    }

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/evict",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(12),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Warm all 40 base dentries.
    for i in 0..40u32 {
        let path = format!("/evict/f{i:02}.txt");
        assert_eq!(
            env.read_to_string(path.as_bytes()).unwrap(),
            format!("payload-{i:02}")
        );
    }
    // Dirty f00 (data copy-up) and f01 (metadata copy-up).
    env.write_all(b"/evict/f00.txt", b"dirty-00!!").unwrap();
    env.vfs
        .chmod(&env.thread, env.fs_ctx, b"/evict/f01.txt", 0o600)
        .unwrap();

    let live_before = efs.filesystem().memory_stats().dentry_live_rows;
    assert!(live_before >= 40);

    let report = efs.filesystem().evict_to_budget(&mut env.thread);
    assert!(
        report.evicted_dentries > 0,
        "cold clean base dentries must be evicted"
    );
    assert!(efs.filesystem().memory_stats().dentry_live_rows <= 16);

    // Cold re-walk re-materializes evicted base files cleanly, and dirty overlay state survives!
    assert_eq!(env.read_to_string(b"/evict/f39.txt").unwrap(), "payload-39");
    assert_eq!(env.read_to_string(b"/evict/f00.txt").unwrap(), "dirty-00!!");
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/evict/f01.txt")
            .unwrap()
            .mode
            & S_ALLPERMS,
        0o600
    );
}

// ---------------------------------------------------------------------------
// W2: ProcFs & SysFs tests
// ---------------------------------------------------------------------------

#[test]
fn procfs_system_files_cpuinfo_meminfo_uptime_version_stat_loadavg_mounts_filesystems() {
    let host = test_host();
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc_x86", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/mnt_tmp", 0o755)
        .unwrap();

    // Simulate a sandbox booted 12.34s ago without mutating the shared host clock.
    let boot_mono = host.monotonic_nanos().saturating_sub(12_340_000_000);
    let proc_arm = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                num_cpus: 4,
                arch: ProcArch::Aarch64,
                total_memory_bytes: 512 * 1024 * 1024,
                boot_monotonic_ns: Some(boot_mono),
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    let _proc_x86 = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc_x86",
            ProcFsConfig {
                num_cpus: 2,
                arch: ProcArch::X86_64,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    // 1. `/proc/cpuinfo` arch-aware (arm64 4 vCPUs & x86_64 2 vCPUs).
    let arm_cpu = env.read_to_string(b"/proc/cpuinfo").unwrap();
    assert_eq!(arm_cpu.matches("processor\t:").count(), 4);
    assert!(arm_cpu.contains("CPU architecture: 8"));
    assert!(arm_cpu.contains("Features\t:"));

    let x86_cpu = env.read_to_string(b"/proc_x86/cpuinfo").unwrap();
    assert_eq!(x86_cpu.matches("processor\t:").count(), 2);
    assert!(x86_cpu.contains("vendor_id\t: GenuineIntel"));
    assert!(x86_cpu.contains("cpu cores\t: 2"));
    assert!(x86_cpu.contains("flags\t\t:"));

    // 2. `/proc/meminfo` reflects configured total + live stats updates + slab bytes.
    let stats = proc_arm.default_stats().expect("default stats");
    stats.set_used_memory_bytes(64 * 1024 * 1024);
    stats.set_cached_bytes(32 * 1024 * 1024);
    let meminfo = env.read_to_string(b"/proc/meminfo").unwrap();
    assert!(meminfo.contains("MemTotal:"));
    assert!(meminfo.contains("524288 kB")); // 512 MiB
    assert!(meminfo.contains("MemFree:"));
    assert!(meminfo.contains("MemAvailable:"));
    assert!(meminfo.contains("Cached:"));
    assert!(meminfo.contains("32768 kB"));
    assert!(meminfo.contains("Slab:"));

    // 3. `/proc/uptime` uses Rule-H1 `host().monotonic_nanos()` and advances monotonically!
    let uptime = env.read_to_string(b"/proc/uptime").unwrap();
    let parts: Vec<&str> = uptime.split_whitespace().collect();
    assert_eq!(parts.len(), 2);
    let secs: f64 = parts[0].parse().unwrap();
    assert!(secs >= 12.34, "expected uptime >= 12.34s, got {uptime}");
    thread::sleep(Duration::from_millis(20));
    let uptime2 = env.read_to_string(b"/proc/uptime").unwrap();
    let secs2: f64 = uptime2.split_whitespace().next().unwrap().parse().unwrap();
    assert!(secs2 >= secs, "uptime must be monotonic: {secs} -> {secs2}");

    // 4. `/proc/version`, `/proc/stat`, `/proc/loadavg`, `/proc/filesystems`.
    let version = env.read_to_string(b"/proc/version").unwrap();
    assert!(version.starts_with("Linux version "));

    let stat_txt = env.read_to_string(b"/proc/stat").unwrap();
    assert!(stat_txt.contains("cpu  "));
    assert!(stat_txt.contains("cpu0 "));
    assert!(stat_txt.contains("cpu3 "));
    assert!(stat_txt.contains("btime "));
    assert!(stat_txt.contains("processes "));
    assert!(stat_txt.contains("procs_running "));

    let loadavg = env.read_to_string(b"/proc/loadavg").unwrap();
    assert_eq!(loadavg.split_whitespace().count(), 5);

    let filesystems = env.read_to_string(b"/proc/filesystems").unwrap();
    assert!(filesystems.contains("nodev\tproc\n"));
    assert!(filesystems.contains("nodev\tsysfs\n"));
    assert!(filesystems.contains("nodev\tcgroup2\n"));
    assert!(filesystems.contains("\textentfs\n"));

    // 5. `/proc/mounts` reflects live mount & umount immediately!
    let mounts_before = env.read_to_string(b"/proc/mounts").unwrap();
    assert!(mounts_before.contains(" / memfs "));
    assert!(mounts_before.contains(" /proc proc "));
    assert!(!mounts_before.contains(" /mnt_tmp tmpfs "));

    let _tmp = env
        .vfs
        .mount_tmpfs(&env.thread, env.fs_ctx, b"/mnt_tmp", Default::default())
        .unwrap();
    let mounts_during = env.read_to_string(b"/proc/mounts").unwrap();
    assert!(mounts_during.contains("tmpfs /mnt_tmp tmpfs rw,relatime 0 0"));

    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/mnt_tmp")
        .unwrap();
    let mounts_after = env.read_to_string(b"/proc/mounts").unwrap();
    assert!(!mounts_after.contains(" /mnt_tmp tmpfs "));
}

#[test]
fn procfs_dynamic_per_pid_self_stat_52_fields_fd_maps_stale_enoent_and_bounded_reclaim() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
        .unwrap();
    let _dev = env
        .vfs
        .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
        .unwrap();

    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                num_cpus: 2,
                max_cached_dentries: 48,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();
    let registry = procfs.process_registry().expect("default registry");

    // Spawn init (PID 1) and fork child (PID 2), plus clone a second thread in PID 2.
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .expect("init");
    assert_eq!(init.tgid, 1);
    let child = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .expect("fork child");
    assert_eq!(child.tgid, 2);
    let child_thr2 = env
        .tasks
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &env.thread)
        .expect("clone thread");

    // Create real file, pipe, eventfd, and PTY slave FDs in child's FdTable!
    let child_fds = FdTable::new(1024);
    let f_reg = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &child_fds,
            b"/hello_proc.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    let (f_pipe_r, f_pipe_w) = env.vfs.create_pipe(&env.thread, &child_fds, 0).unwrap();
    let f_efd = env
        .vfs
        .create_eventfd(&env.thread, &child_fds, 0, 0)
        .unwrap();
    let f_ptmx = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &child_fds,
            b"/dev/ptmx",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .pty_ioctl(&env.thread, &child_fds, f_ptmx, PtyIoctl::TiocSPtlck(false))
        .unwrap();
    let f_pts0 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &child_fds,
            b"/dev/pts/0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Populate metadata for PID 1 and PID 2.
    registry.set_comm(1, "init");
    registry.set_exe(1, "/sbin/init");
    registry.set_comm(2, "worker-app");
    registry.set_cmdline(
        2,
        vec!["/usr/bin/worker".into(), "--port".into(), "8080".into()],
    );
    registry.set_exe(2, "/usr/bin/worker");
    registry.set_fd_table(2, Arc::clone(&child_fds));
    registry.set_ids(2, [1000, 1000, 1000, 1000], [1000, 1000, 1000, 1000]);
    registry.set_vm_stats(2, 16 * 1024 * 1024, 4 * 1024 * 1024);
    registry.set_sig_masks(2, 0x0001, 0x0002, 0x0004, 0x0008, 0x0010);
    registry.set_limits(
        2,
        ProcLimits {
            nofile: ProcRlimit::new(Some(2048), Some(65536)),
            ..ProcLimits::default()
        },
    );

    // Build a real `VmaInfo` from `MmManager` and convert via `ProcVmaInfo::from_vma_info`!
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let mm = MmManager::new(&mm_tables, pool, platform, MmConfig::default()).unwrap();
    let as_h = mm.create_address_space(&env.thread).unwrap();
    let vmas: Vec<ProcVmaInfo> = mm
        .list_vmas(as_h)
        .unwrap()
        .iter()
        .map(|v| ProcVmaInfo::from_vma_info(v, 0, 0, 0, Some("[sigreturn]".into())))
        .collect();
    registry.set_vmas(2, vmas);
    mm.destroy_address_space(&env.thread, as_h).unwrap();

    // 1. `/proc/self` dynamically tracks calling task's TGID!
    with_proc_tgid(1, || {
        assert_eq!(
            env.vfs
                .readlink(&env.thread, env.fs_ctx, b"/proc/self")
                .unwrap(),
            b"1"
        );
        assert_eq!(env.read_to_string(b"/proc/self/comm").unwrap(), "init\n");
    });
    with_proc_tgid(2, || {
        assert_eq!(
            env.vfs
                .readlink(&env.thread, env.fs_ctx, b"/proc/self")
                .unwrap(),
            b"2"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/comm").unwrap(),
            "worker-app\n"
        );
        let self_mounts = env.read_to_string(b"/proc/self/mounts").unwrap();
        assert!(self_mounts.contains(" /proc proc "));
    });

    // 2. `/proc/2/stat` MUST have exact 52 Linux fields!
    let stat_line = env.read_to_string(b"/proc/2/stat").unwrap();
    let trimmed = stat_line.trim_end();
    let close_paren = trimmed.rfind(')').expect("closing paren in stat");
    let prefix = &trimmed[..=close_paren];
    assert_eq!(prefix, "2 (worker-app)");
    let rest_fields: Vec<&str> = trimmed[close_paren + 1..].split_whitespace().collect();
    assert_eq!(
        rest_fields.len(),
        50,
        "fields 3..=52 must be exactly 50 fields (total 52): {stat_line}"
    );
    assert_eq!(rest_fields[0], "R"); // field 3: state
    assert_eq!(rest_fields[1], "1"); // field 4: ppid
    assert_eq!(rest_fields[17], "2"); // field 20: num_threads == 2!

    // 3. `/proc/2/status`, `cmdline`, `exe`, `maps`, `limits`, `cgroup`, `oom_score_adj`.
    let status = env.read_to_string(b"/proc/2/status").unwrap();
    assert!(status.contains("Name:\tworker-app\n"));
    assert!(status.contains("State:\tR (running)\n"));
    assert!(status.contains("Tgid:\t2\n"));
    assert!(status.contains("Pid:\t2\n"));
    assert!(status.contains("PPid:\t1\n"));
    assert!(status.contains("Threads:\t2\n"));
    assert!(status.contains("Uid:\t1000\t1000\t1000\t1000\n"));
    assert!(status.contains("Gid:\t1000\t1000\t1000\t1000\n"));
    assert!(status.contains("SigPnd:\t0000000000000001\n"));
    assert!(status.contains("SigBlk:\t0000000000000004\n"));
    assert!(status.contains("SigIgn:\t0000000000000008\n"));
    assert!(status.contains("SigCgt:\t0000000000000010\n"));
    assert!(status.contains("VmSize:"));
    assert!(status.contains("16384 kB"));
    assert!(status.contains("VmRSS:"));
    assert!(status.contains("4096 kB"));

    assert_eq!(
        env.read_all(b"/proc/2/cmdline").unwrap(),
        b"/usr/bin/worker\0--port\08080\0"
    );
    assert_eq!(
        env.vfs
            .readlink(&env.thread, env.fs_ctx, b"/proc/2/exe")
            .unwrap(),
        b"/usr/bin/worker"
    );
    let maps = env.read_to_string(b"/proc/2/maps").unwrap();
    assert!(maps.contains("[sigreturn]"));
    assert!(maps.contains("r-xp"));

    let limits = env.read_to_string(b"/proc/2/limits").unwrap();
    assert!(limits.contains("Max open files"));
    assert!(limits.contains("2048"));
    assert!(limits.contains("65536"));

    assert_eq!(env.read_to_string(b"/proc/2/cgroup").unwrap(), "0::/\n");

    assert_eq!(env.read_to_string(b"/proc/2/oom_score_adj").unwrap(), "0\n");
    env.write_all(b"/proc/2/oom_score_adj", b"-500\n").unwrap();
    assert_eq!(
        env.read_to_string(b"/proc/2/oom_score_adj").unwrap(),
        "-500\n"
    );
    assert_eq!(
        env.write_all(b"/proc/2/oom_score_adj", b"2000\n")
            .unwrap_err(),
        Errno::EINVAL
    );

    // 4. `/proc/2/fd/*` enumerates open FDs and resolves exact symlink targets!
    let fd_entries = env.readdir_names(b"/proc/2/fd").unwrap();
    assert!(fd_entries.contains(&f_reg.to_string()));
    assert!(fd_entries.contains(&f_pipe_r.to_string()));
    assert!(fd_entries.contains(&f_efd.to_string()));
    assert!(fd_entries.contains(&f_pts0.to_string()));

    let reg_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_reg}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reg_link, "/hello_proc.txt");

    let pipe_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_pipe_r}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert!(pipe_link.starts_with("pipe:["), "got {pipe_link}");

    let efd_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_efd}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(efd_link, "anon_inode:[eventfd]");

    let pts_link = String::from_utf8(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_pts0}").as_bytes(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pts_link, "/dev/pts/0");

    // Closing an FD immediately invalidates `/proc/2/fd/<closed>` -> `-ENOENT`!
    env.vfs.close(&env.thread, &child_fds, f_efd).unwrap();
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/2/fd/{f_efd}").as_bytes()
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // Close remaining child FDs cleanly.
    env.vfs.close(&env.thread, &child_fds, f_pts0).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_ptmx).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_pipe_w).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_pipe_r).unwrap();
    env.vfs.close(&env.thread, &child_fds, f_reg).unwrap();

    // 5. Exit child's two threads -> becomes zombie ('Z'), then reap -> `-ENOENT`!
    let _ = env
        .tasks
        .exit_task_with_status(child_thr2.owner, ExitStatus::Normal(0), &env.thread);
    let _ = env
        .tasks
        .exit_task_with_status(child.owner, ExitStatus::Normal(7), &env.thread);
    let zombie_stat = env.read_to_string(b"/proc/2/stat").unwrap();
    assert!(
        zombie_stat.contains(") Z "),
        "expected zombie state in {zombie_stat}"
    );

    let mut deferred = DeferredList::new();
    let reaped = env
        .tasks
        .wait_for_child(&init.owner, 2, WNOHANG, &mut env.thread, &mut deferred)
        .unwrap()
        .expect("reap pid 2");
    assert_eq!(reaped.pid, 2);

    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/2")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/2/stat")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/99999")
            .unwrap_err(),
        Errno::ENOENT
    );
    let proc_entries = env.readdir_names(b"/proc").unwrap();
    assert!(proc_entries.contains(&"1".to_string()));
    assert!(!proc_entries.contains(&"2".to_string()));

    // 6. High-churn leak check: spawn, inspect `/proc/<pid>/{stat,status}`, exit, and reap
    //    120 distinct processes -> dentry count & dynamic attr nodes MUST stay strictly bounded!
    for _ in 0..120 {
        let p = env
            .tasks
            .fork_process(&init.owner, ForkOptions::default(), &env.thread)
            .unwrap();
        let pid = p.tgid;
        let _ = env
            .read_to_string(format!("/proc/{pid}/stat").as_bytes())
            .unwrap();
        let _ = env
            .read_to_string(format!("/proc/{pid}/status").as_bytes())
            .unwrap();
        let _ = env
            .tasks
            .exit_task_with_status(p.owner, ExitStatus::Normal(0), &env.thread);
        let _ = env
            .tasks
            .wait_for_child(
                &init.owner,
                pid as i32,
                WNOHANG,
                &mut env.thread,
                &mut deferred,
            )
            .unwrap();
    }
    procfs.reclaim_stale(&mut env.thread);
    let live_dentries = procfs.filesystem().memory_stats().dentry_live_rows;
    let dyn_nodes = procfs.dynamic_attr_node_count();
    assert!(
        live_dentries <= 64,
        "procfs leaked dentries across 120 exited processes: {live_dentries}"
    );
    assert!(
        dyn_nodes <= 64,
        "procfs leaked AttrFileStore nodes across 120 exited processes: {dyn_nodes}"
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn sysfs_cpu_topology_1_and_4_vcpus_thp_and_cgroup_mountpoint() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys1", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys4", 0o555)
        .unwrap();

    let _sys1 = env
        .vfs
        .mount_sysfs(
            &env.thread,
            env.fs_ctx,
            b"/sys1",
            SysFsConfig {
                num_cpus: 1,
                ..SysFsConfig::default()
            },
        )
        .unwrap();
    let _sys4 = env
        .vfs
        .mount_sysfs(
            &env.thread,
            env.fs_ctx,
            b"/sys4",
            SysFsConfig {
                num_cpus: 4,
                max_cpus: Some(8),
                ..SysFsConfig::default()
            },
        )
        .unwrap();

    // 1 vCPU layout.
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/online")
            .unwrap(),
        "0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/possible")
            .unwrap(),
        "0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/present")
            .unwrap(),
        "0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys1/devices/system/cpu/cpu0/online")
            .unwrap(),
        "1\n"
    );
    assert_eq!(
        env.vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                b"/sys1/devices/system/cpu/cpu1/online"
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // 4 vCPU (max 8) layout.
    assert_eq!(
        env.read_to_string(b"/sys4/devices/system/cpu/online")
            .unwrap(),
        "0-3\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys4/devices/system/cpu/possible")
            .unwrap(),
        "0-7\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys4/devices/system/cpu/present")
            .unwrap(),
        "0-3\n"
    );
    for i in 0..4 {
        let p = format!("/sys4/devices/system/cpu/cpu{i}/online");
        assert_eq!(env.read_to_string(p.as_bytes()).unwrap(), "1\n");
    }
    assert_eq!(
        env.vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                b"/sys4/devices/system/cpu/cpu4/online"
            )
            .unwrap_err(),
        Errno::ENOENT
    );

    // Transparent hugepage informational file is read-only.
    assert_eq!(
        env.read_to_string(b"/sys4/kernel/mm/transparent_hugepage/enabled")
            .unwrap(),
        "always [madvise] never\n"
    );
    assert_eq!(
        env.write_all(b"/sys4/kernel/mm/transparent_hugepage/enabled", b"never\n")
            .unwrap_err(),
        Errno::EACCES
    );

    // `/sys/fs/cgroup` mountpoint directory exists and is a directory.
    let cg_st = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/sys4/fs/cgroup")
        .unwrap();
    assert_eq!(cg_st.mode & S_IFMT, S_IFDIR);
}

// ---------------------------------------------------------------------------
// W5: CgroupFs tests (byte-for-byte compatible with `rvisor-guest/src/cgroup.rs`)
// ---------------------------------------------------------------------------

/// Exact mirror of `rvisor-guest/src/cgroup.rs::parse_kv_u64_map` to verify byte-for-byte
/// compatibility without violating Rule 1 (no dependency from `rvisor-kernel-fs` on `rvisor-guest`).
fn parse_kv_u64_map_like_guest(s: &str) -> Result<BTreeMap<String, u64>, &'static str> {
    let mut map = BTreeMap::new();
    for line in s.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_ascii_whitespace();
        let key = parts.next().ok_or("missing key")?;
        let val = parts
            .next()
            .ok_or("missing value")?
            .parse::<u64>()
            .map_err(|_| "invalid u64")?;
        if parts.next().is_some() {
            return Err("trailing token");
        }
        if map.insert(key.to_string(), val).is_some() {
            return Err("duplicate key");
        }
    }
    Ok(map)
}

#[test]
fn cgroupfs_byte_for_byte_format_live_procs_validation_and_enforcement() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys", 0o555)
        .unwrap();
    let _sysfs = env
        .vfs
        .mount_sysfs(&env.thread, env.fs_ctx, b"/sys", SysFsConfig::default())
        .unwrap();

    // Mount CgroupFs directly onto SysFs's `/sys/fs/cgroup` mountpoint!
    let cgroupfs = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/sys/fs/cgroup",
            CgroupConfig {
                writable: true,
                memory_max: CgroupLimit::Value(512 * 1024 * 1024),
                memory_current: 1024 * 1024,
                cpu_max: CgroupCpuMax::new(CgroupLimit::Value(200_000), 100_000).unwrap(),
                pids_max: CgroupLimit::Value(64),
                ..CgroupConfig::default()
            },
        )
        .unwrap();
    let ctrl = cgroupfs.controller();

    // 1. Verify exact formats on initial read.
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.controllers")
            .unwrap(),
        "cpu memory pids\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.subtree_control")
            .unwrap(),
        "\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "536870912\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.current")
            .unwrap(),
        "1048576\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cpu.max").unwrap(),
        "200000 100000\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.max").unwrap(),
        "64\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.events").unwrap(),
        "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.pressure")
            .unwrap(),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
         full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
    );

    // 2. Verify `cgroup.procs` & `pids.current` reflect live `TaskTables` tasks!
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let child = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .unwrap();
    let thr = env
        .tasks
        .clone_thread_with_options(&child.owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.procs").unwrap(),
        "1\n2\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.current").unwrap(),
        "3\n"
    );

    // Exit extra thread -> pids.current drops to 2 while PID 2 remains in cgroup.procs.
    let _ = env
        .tasks
        .exit_task_with_status(thr.owner, ExitStatus::Normal(0), &env.thread);
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.current").unwrap(),
        "2\n"
    );
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.procs").unwrap(),
        "1\n2\n"
    );

    // 3. Valid & invalid writes (`-EINVAL`) across all writable cgroup v2 files!
    env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"+cpu +memory\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.subtree_control")
            .unwrap(),
        "cpu memory\n"
    );
    env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"-cpu +pids\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cgroup.subtree_control")
            .unwrap(),
        "memory pids\n"
    );
    assert_eq!(
        env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"cpu\n")
            .unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        env.write_all(b"/sys/fs/cgroup/cgroup.subtree_control", b"+unknown\n")
            .unwrap_err(),
        Errno::EINVAL
    );

    env.write_all(b"/sys/fs/cgroup/memory.max", b"max\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "max\n"
    );
    env.write_all(b"/sys/fs/cgroup/memory.max", b"16777216\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "16777216\n"
    );
    for bad in [&b""[..], b"-1\n", b"notanumber\n", b"+123\n", b"123 456\n"] {
        assert_eq!(
            env.write_all(b"/sys/fs/cgroup/memory.max", bad)
                .unwrap_err(),
            Errno::EINVAL,
            "memory.max must reject {:?}",
            String::from_utf8_lossy(bad)
        );
    }

    env.write_all(b"/sys/fs/cgroup/cpu.max", b"max 50000\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cpu.max").unwrap(),
        "max 50000\n"
    );
    env.write_all(b"/sys/fs/cgroup/cpu.max", b"25000\n")
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/cpu.max").unwrap(),
        "25000 50000\n"
    );
    for bad in [
        &b""[..],
        b"0 100000\n",
        b"100000 0\n",
        b"max 0\n",
        b"-5 100000\n",
        b"10000 20000 30000\n",
    ] {
        assert_eq!(
            env.write_all(b"/sys/fs/cgroup/cpu.max", bad).unwrap_err(),
            Errno::EINVAL,
            "cpu.max must reject {:?}",
            String::from_utf8_lossy(bad)
        );
    }

    env.write_all(b"/sys/fs/cgroup/pids.max", b"3\n").unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/pids.max").unwrap(),
        "3\n"
    );
    assert_eq!(
        env.write_all(b"/sys/fs/cgroup/pids.max", b"-2\n")
            .unwrap_err(),
        Errno::EINVAL
    );

    // 4. Live controller enforcement & PSI / events formatting.
    ctrl.set_memory_current(15 * 1024 * 1024);
    assert!(ctrl.check_memory_limit(1024 * 1024).is_ok());
    assert_eq!(
        ctrl.check_memory_limit(2 * 1024 * 1024).unwrap_err(),
        Errno::ENOMEM
    );
    assert!(ctrl.check_pids_limit(1).is_ok());
    assert_eq!(ctrl.check_pids_limit(2).unwrap_err(), Errno::EAGAIN);

    ctrl.set_memory_pressure(MemoryPressure {
        some: MemoryPressureLine {
            avg10: 1.25,
            avg60: 0.50,
            avg300: 0.10,
            total_us: 4200,
        },
        full: MemoryPressureLine {
            avg10: 0.25,
            avg60: 0.10,
            avg300: 0.00,
            total_us: 900,
        },
    });
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.pressure")
            .unwrap(),
        "some avg10=1.25 avg60=0.50 avg300=0.10 total=4200\n\
         full avg10=0.25 avg60=0.10 avg300=0.00 total=900\n"
    );

    ctrl.record_memory_event(MemoryEventKind::Low);
    ctrl.record_memory_event(MemoryEventKind::High);
    ctrl.record_memory_event(MemoryEventKind::High);
    ctrl.record_memory_event(MemoryEventKind::Max);
    ctrl.record_memory_event(MemoryEventKind::Oom);
    ctrl.record_memory_event(MemoryEventKind::OomKill);
    ctrl.record_memory_event(MemoryEventKind::OomGroupKill);
    let ev_txt = env.read_to_string(b"/sys/fs/cgroup/memory.events").unwrap();
    let parsed = parse_kv_u64_map_like_guest(&ev_txt).expect("guest kv parser");
    assert_eq!(parsed.get("low"), Some(&1));
    assert_eq!(parsed.get("high"), Some(&2));
    assert_eq!(parsed.get("max"), Some(&1));
    assert_eq!(parsed.get("oom"), Some(&1));
    assert_eq!(parsed.get("oom_kill"), Some(&1));
    assert_eq!(parsed.get("oom_group_kill"), Some(&1));

    // Read-only cgroup mount rejects writes cleanly.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/cg_ro", 0o555)
        .unwrap();
    let _cg_ro = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/cg_ro",
            CgroupConfig {
                writable: false,
                ..CgroupConfig::default()
            },
        )
        .unwrap();
    assert_eq!(
        env.write_all(b"/cg_ro/memory.max", b"4096\n").unwrap_err(),
        Errno::EACCES
    );

    // Cleanly reap child before exiting test.
    let _ = env
        .tasks
        .exit_task_with_status(child.owner, ExitStatus::Normal(0), &env.thread);
    let mut deferred = DeferredList::new();
    let _ = env
        .tasks
        .wait_for_child(&init.owner, 2, WNOHANG, &mut env.thread, &mut deferred)
        .unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn cgroupfs_memory_events_attr_notifier_and_epoll_pri_wakeup() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys", 0o555)
        .unwrap();
    let _sysfs = env
        .vfs
        .mount_sysfs(&env.thread, env.fs_ctx, b"/sys", SysFsConfig::default())
        .unwrap();
    let cgroupfs = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/sys/fs/cgroup",
            CgroupConfig::default(),
        )
        .unwrap();
    let ctrl = Arc::clone(cgroupfs.controller());

    let task = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();

    // Open `memory.events` and watch it via real `epoll` for `EPOLLPRI`!
    let ev_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sys/fs/cgroup/memory.events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let epfd = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            epfd,
            EPOLL_CTL_ADD,
            ev_fd,
            Some(EpollEvent {
                events: EPOLLPRI,
                data: 0xC600_0001,
            }),
        )
        .unwrap();

    // Initially NO `EPOLLPRI` should fire (non-blocking 0-deadline check).
    let now_dl = env.tasks.clock_rebase().now_nanos(ClockId::Monotonic);
    let mut out = [EpollEvent::default(); 4];
    let initial = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, now_dl)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    assert!(matches!(
        initial,
        EpollWaitOutcome::Ready(0) | EpollWaitOutcome::TimedOut
    ));

    // Spawn a background thread that triggers `record_memory_event` shortly after we block in `epoll_wait`!
    let ctrl_bg = Arc::clone(&ctrl);
    let bg = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        let _ = ctrl_bg.record_memory_event(MemoryEventKind::High);
    });

    let wait_dl = env
        .tasks
        .clock_rebase()
        .now_nanos(ClockId::Monotonic)
        .saturating_add(5_000_000_000);
    let woke = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, wait_dl)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    bg.join().unwrap();

    assert_eq!(woke, EpollWaitOutcome::Ready(1));
    assert_eq!(out[0].data, 0xC600_0001);
    assert_ne!(out[0].events & EPOLLPRI, 0);

    // Read `memory.events` at offset 0 -> gets updated counter AND re-arms `EPOLLPRI`!
    let mut buf = [0u8; 512];
    let n = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd, &mut buf)
        .unwrap();
    let txt = core::str::from_utf8(&buf[..n]).unwrap();
    assert!(txt.contains("high 1\n"), "expected high 1 in {txt}");

    // Immediately re-checking with 0 timeout must NOT spuriously fire `EPOLLPRI`.
    let now_dl2 = env.tasks.clock_rebase().now_nanos(ClockId::Monotonic);
    let rearmed = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, now_dl2)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    assert!(matches!(
        rearmed,
        EpollWaitOutcome::Ready(0) | EpollWaitOutcome::TimedOut
    ));

    // Deferred notification path (`record_memory_event_deferred`) also wakes `epoll` cleanly!
    let (_seq, deferred) = ctrl.record_memory_event_deferred(MemoryEventKind::Oom);
    deferred.dispatch();
    let woke2 = env
        .vfs
        .epoll_wait(
            &env.fds,
            epfd,
            &mut out,
            Some(Deadline::new(ClockId::Monotonic, now_dl2)),
            &task.owner,
            &mut env.thread,
        )
        .unwrap();
    assert_eq!(woke2, EpollWaitOutcome::Ready(1));
    assert_ne!(out[0].events & EPOLLPRI, 0);

    env.vfs
        .lseek(&env.thread, &env.fds, ev_fd, SeekFrom::Start(0))
        .unwrap();
    let n2 = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd, &mut buf)
        .unwrap();
    let txt2 = core::str::from_utf8(&buf[..n2]).unwrap();
    assert!(
        txt2.contains("high 1\n") && txt2.contains("oom 1\n"),
        "got {txt2}"
    );

    env.vfs.close(&env.thread, &env.fds, epfd).unwrap();
    env.vfs.close(&env.thread, &env.fds, ev_fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn extentfs_edge_cases_o_trunc_o_append_cross_extent_sparse_write_and_hardlink_unlink() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/edge", 0o755)
        .unwrap();

    const EXT: u64 = 64 * 1024;
    let mut b = MemoryImageBuilder::new();
    // 1. Multi-extent file (3 x 64 KiB extents) for cross-extent write + O_APPEND.
    let b0 = b.add_blob(vec![0x11; EXT as usize]);
    let b1 = b.add_blob(vec![0x22; EXT as usize]);
    let b2 = b.add_blob(vec![0x33; EXT as usize]);
    b.add_file_with_extents(
        1,
        b"multi.bin",
        0o644,
        3 * EXT,
        vec![
            ImageExtentDesc {
                file_offset: 0,
                len: EXT,
                blob_id: b0,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: EXT,
                len: EXT,
                blob_id: b1,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: 2 * EXT,
                len: EXT,
                blob_id: b2,
                blob_offset: 0,
            },
        ],
    );
    // 2. Sparse file: 4 KiB @ 0, 60 KiB hole, 4 KiB @ 64 KiB.
    let s0 = b.add_blob(vec![0xAA; PAGE_SIZE]);
    let s1 = b.add_blob(vec![0xBB; PAGE_SIZE]);
    b.add_file_with_extents(
        1,
        b"hole.bin",
        0o644,
        EXT + PAGE_U64,
        vec![
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: s0,
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: EXT,
                len: PAGE_U64,
                blob_id: s1,
                blob_offset: 0,
            },
        ],
    );
    // 3. File to open with O_TRUNC.
    b.add_file(
        1,
        b"trunc.txt",
        0o644,
        b"old base content that disappears on O_TRUNC",
    );
    // 4. Hardlinked base pair (`h1` and `h2` share inode, nlink = 2).
    let hl_ino = b.add_file(1, b"h1.txt", 0o644, b"shared-hardlink");
    b.add_hardlink(1, b"h2.txt", hl_ino);
    // 5. Base file to overwrite via rename from overlay file, then unlink -> must NOT resurrect.
    b.add_file(1, b"target.txt", 0o644, b"original-target");

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/edge",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig {
                max_copyup_extent_size: EXT,
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // (a) Writing purely inside a sparse hole copies up ZERO base extents!
    let fd_hole = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/hole.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .pwrite(
            &env.thread,
            &env.fds,
            fd_hole,
            4 * PAGE_U64,
            &[0x55; PAGE_SIZE],
        )
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 0);
    let hole_data = env.read_all(b"/edge/hole.bin").unwrap();
    assert!(hole_data[..PAGE_SIZE].iter().all(|&x| x == 0xAA));
    assert!(hole_data[PAGE_SIZE..4 * PAGE_SIZE].iter().all(|&x| x == 0));
    assert!(
        hole_data[4 * PAGE_SIZE..5 * PAGE_SIZE]
            .iter()
            .all(|&x| x == 0x55)
    );
    assert!(
        hole_data[5 * PAGE_SIZE..EXT as usize]
            .iter()
            .all(|&x| x == 0)
    );
    assert!(hole_data[EXT as usize..].iter().all(|&x| x == 0xBB));
    env.vfs.close(&env.thread, &env.fds, fd_hole).unwrap();

    // (b) Cross-extent write straddling boundary between extent 0 and extent 1 copies up EXACTLY 2 extents!
    let fd_multi = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/multi.bin",
            OpenFlags::RDWR | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    env.vfs
        .pwrite(&env.thread, &env.fds, fd_multi, EXT - 512, &[0xEE; 1024])
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 2);
    assert_eq!(efs.stats().data_bytes_copied_up, 2 * EXT);
    // O_APPEND writes at EOF without touching extent 2 (still only 2 copied-up extents!).
    env.vfs
        .write(&env.thread, &env.fds, fd_multi, b"appended-tail")
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 2);
    let mut tail = [0u8; 13];
    env.vfs
        .pread(&env.thread, &env.fds, fd_multi, 3 * EXT, &mut tail)
        .unwrap();
    assert_eq!(&tail, b"appended-tail");
    env.vfs.close(&env.thread, &env.fds, fd_multi).unwrap();

    // (c) Open base file with O_TRUNC truncates to 0 without copying up old base extent!
    let copied_before = efs.stats().data_extents_copied_up;
    let fd_tr = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/trunc.txt",
            OpenFlags::RDWR | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(env.vfs.fstat(&env.thread, &env.fds, fd_tr).unwrap().size, 0);
    env.vfs.write(&env.thread, &env.fds, fd_tr, b"new").unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_tr).unwrap();
    assert_eq!(env.read_to_string(b"/edge/trunc.txt").unwrap(), "new");
    assert_eq!(efs.stats().data_extents_copied_up, copied_before);

    // (d) Unlink h1 BEFORE h2 was ever looked up -> h2 MUST observe nlink == 1!
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/edge/h1.txt")
        .unwrap();
    let st_h2 = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/edge/h2.txt")
        .unwrap();
    assert_eq!(st_h2.nlink, 1);
    assert_eq!(
        env.read_to_string(b"/edge/h2.txt").unwrap(),
        "shared-hardlink"
    );

    // (e) Rename overlay file over base `target.txt`, then unlink -> base `target.txt` stays gone!
    let fd_ov = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/replacement.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd_ov, b"new-target")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_ov).unwrap();
    env.vfs
        .rename(
            &env.thread,
            env.fs_ctx,
            b"/edge/replacement.txt",
            b"/edge/target.txt",
            0,
        )
        .unwrap();
    assert_eq!(
        env.read_to_string(b"/edge/target.txt").unwrap(),
        "new-target"
    );
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/edge/target.txt")
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/edge/target.txt")
            .unwrap_err(),
        Errno::ENOENT
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn m2_concurrent_stress_extentfs_copyup_and_procfs_pid_churn() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/c_img", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();

    const EXT: u64 = 64 * 1024;
    let mut b = MemoryImageBuilder::new();
    let mut exts = Vec::new();
    for i in 0..8u64 {
        let blob = b.add_blob(vec![(i as u8) + 1; EXT as usize]);
        exts.push(ImageExtentDesc {
            file_offset: i * EXT,
            len: EXT,
            blob_id: blob,
            blob_offset: 0,
        });
    }
    b.add_file_with_extents(1, b"shared.bin", 0o644, 8 * EXT, exts);

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/c_img",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig {
                max_copyup_extent_size: EXT,
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                num_cpus: 4,
                max_cached_dentries: 48,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();

    // 4 worker threads concurrently writing distinct 4 KiB slices inside the SAME extent #3
    // + reading `/proc/mounts` and `/proc/1/stat` while main thread churns child PIDs!
    let mut handles = Vec::new();
    for tid_idx in 0..4u64 {
        let vfs = Arc::clone(&env.vfs);
        let q = Arc::clone(&env.quiescence);
        let fs_ctx = env.fs_ctx;
        handles.push(thread::spawn(move || {
            let thr = q.register();
            let fds = FdTable::new(128);
            let fd = vfs
                .open(&thr, fs_ctx, &fds, b"/c_img/shared.bin", OpenFlags::RDWR, 0)
                .unwrap();
            let off = 3 * EXT + tid_idx * PAGE_U64;
            let marker = 0xA0 + tid_idx as u8;
            let payload = vec![marker; PAGE_SIZE];
            vfs.pwrite(&thr, &fds, fd, off, &payload).unwrap();

            let mut verify = vec![0u8; PAGE_SIZE];
            vfs.pread(&thr, &fds, fd, off, &mut verify).unwrap();
            assert!(verify.iter().all(|&x| x == marker));
            vfs.close(&thr, &fds, fd).unwrap();

            // Also concurrently read `/proc` while main thread forks & reaps children!
            for _ in 0..30 {
                let pfd = vfs
                    .open(&thr, fs_ctx, &fds, b"/proc/1/stat", OpenFlags::RDONLY, 0)
                    .unwrap();
                let mut buf = [0u8; 256];
                let n = vfs.read(&thr, &fds, pfd, &mut buf).unwrap();
                assert!(n > 0);
                vfs.close(&thr, &fds, pfd).unwrap();

                let mfd = vfs
                    .open(&thr, fs_ctx, &fds, b"/proc/mounts", OpenFlags::RDONLY, 0)
                    .unwrap();
                let n2 = vfs.read(&thr, &fds, mfd, &mut buf).unwrap();
                assert!(n2 > 0);
                vfs.close(&thr, &fds, mfd).unwrap();
            }
            assert_eq!(held_lock_count(), 0);
        }));
    }

    let mut deferred = DeferredList::new();
    for _ in 0..40 {
        let child = env
            .tasks
            .fork_process(&init.owner, ForkOptions::default(), &env.thread)
            .unwrap();
        let pid = child.tgid;
        let _ = env.read_to_string(format!("/proc/{pid}/stat").as_bytes());
        let _ = env
            .tasks
            .exit_task_with_status(child.owner, ExitStatus::Normal(0), &env.thread);
        let _ = env.tasks.wait_for_child(
            &init.owner,
            pid as i32,
            WNOHANG,
            &mut env.thread,
            &mut deferred,
        );
    }

    for h in handles {
        h.join().unwrap();
    }

    // All 4 concurrent writers hit extent #3 -> EXACTLY 1 extent copied up, zero double copy-up!
    assert_eq!(efs.stats().data_extents_copied_up, 1);
    assert_eq!(efs.stats().data_bytes_copied_up, EXT);

    // Verify all 4 non-overlapping 4 KiB regions inside extent #3 survived intact + untouched extent #0!
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/c_img/shared.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut page = [0u8; PAGE_SIZE];
    for tid_idx in 0..4u64 {
        env.vfs
            .pread(
                &env.thread,
                &env.fds,
                fd,
                3 * EXT + tid_idx * PAGE_U64,
                &mut page,
            )
            .unwrap();
        assert!(page.iter().all(|&x| x == 0xA0 + tid_idx as u8));
    }
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut page)
        .unwrap();
    assert!(page.iter().all(|&x| x == 1));
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();

    procfs.reclaim_stale(&mut env.thread);
    assert!(procfs.filesystem().memory_stats().dentry_live_rows <= 64);
    assert_eq!(held_lock_count(), 0);
}

// Keep `S_IFLNK` / `S_IFREG` verified in scope.
#[allow(dead_code)]
const _SANITY_MODES: (u32, u32) = (S_IFREG, S_IFLNK);
