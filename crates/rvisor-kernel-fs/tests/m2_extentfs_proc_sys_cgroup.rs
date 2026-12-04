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

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Barrier, Mutex, OnceLock, RwLock};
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
    AttrTree, CgroupConfig, CgroupCpuMax, CgroupLimit, CreateInodeSpec, EPOLL_CTL_ADD, EPOLLPRI,
    EpollEvent, EpollWaitOutcome, ExtentFsConfig, ExtentImageSource, FdTable, FileContentHost,
    FsBudget, ImageBlobId, ImageDirEntry, ImageExtentDesc, ImageInodeInfo, MAX_PROC_FD, MemFs,
    MemoryEventKind, MemoryImageBuilder, MemoryPressure, MemoryPressureLine, MountFlags, OpenFlags,
    PollEvents, PollFd, PollOutcome, ProcArch, ProcFsConfig, ProcLimits, ProcMemorySnapshot,
    ProcRlimit, ProcSystemStats, ProcVmaInfo, PtyIoctl, RENAME_NOREPLACE, ReadOnlyAttr, S_ALLPERMS,
    S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, SeekFrom, StandaloneFileContentHost, SysFsConfig, UtimeSpec,
    Vfs, with_proc_tgid,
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

/// `MemoryImageSource` that opts in to [`ExtentImageSource::direct_reads`].
struct DirectReads(Arc<dyn ExtentImageSource>);

impl ExtentImageSource for DirectReads {
    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        self.0.lookup_child(parent_id, name)
    }
    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
        self.0.readdir(dir_id)
    }
    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
        self.0.inode_info(id)
    }
    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno> {
        self.0.read_symlink(id)
    }
    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
        self.0.file_extents(id)
    }
    fn read_blob_range(&self, id: ImageBlobId, off: u64, dst: &mut [u8]) -> Result<usize, Errno> {
        self.0.read_blob_range(id, off, dst)
    }
    fn direct_reads(&self) -> bool {
        true
    }
}

#[test]
fn extentfs_f3_file_content_mmap_coherence_and_truncate_sigbus() {
    mmap_coherence_and_truncate_sigbus(false);
}

/// Reads of an unmodified base file bypass the page cache; once a `MAP_SHARED` store, a
/// `pwrite` or a truncate has touched the file, reads see exactly what the mappings see.
#[test]
fn extentfs_direct_reads_mmap_coherence_and_truncate_sigbus() {
    mmap_coherence_and_truncate_sigbus(true);
}

fn mmap_coherence_and_truncate_sigbus(direct: bool) {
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
    let image: Arc<dyn ExtentImageSource> = match direct {
        true => Arc::new(DirectReads(b.build())),
        false => b.build(),
    };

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

    let pread_all = || {
        let mut buf = vec![0u8; 4 * PAGE_SIZE];
        let n = env
            .vfs
            .pread(&env.thread, &env.fds, fd, 0, &mut buf)
            .unwrap();
        buf.truncate(n);
        buf
    };
    assert_eq!(pread_all(), initial);
    let cached = mm.file_content_info(fc).unwrap().cached_pages;
    assert_eq!(
        cached == 0,
        direct,
        "direct reads leave the page cache alone"
    );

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
    let mut want = initial.clone();
    want[PAGE_SIZE..PAGE_SIZE + 16].fill(0x55);
    assert_eq!(pread_all(), want, "MAP_SHARED store visible to read");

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
    want[..16].fill(0x77);
    assert_eq!(pread_all(), want[..PAGE_SIZE]);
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
fn procfs_arm64_cpuinfo_features_match_guest_view_and_omit_hidden_bits() {
    use rvisor_kernel_arch::arm64::{CpuFeatures, hwcap, hwcap2};

    fn arm64_features_line(hwcap_bits: u64, hwcap2_bits: u64) -> String {
        let env = TestEnv::new();
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
            .unwrap();
        let _proc = env
            .vfs
            .mount_procfs(
                &env.thread,
                env.fs_ctx,
                b"/proc",
                ProcFsConfig {
                    num_cpus: 1,
                    arch: ProcArch::Aarch64,
                    arm64_hwcap: hwcap_bits,
                    arm64_hwcap2: hwcap2_bits,
                    ..ProcFsConfig::default()
                },
            )
            .unwrap();
        let cpuinfo = env.read_to_string(b"/proc/cpuinfo").unwrap();
        let line = cpuinfo
            .lines()
            .find(|l| l.starts_with("Features\t:"))
            .expect("missing Features line in /proc/cpuinfo");
        line.strip_prefix("Features\t:").unwrap().trim().to_string()
    }

    // 1. Default / zero bits -> empty Features list.
    assert_eq!(arm64_features_line(0, 0), "");

    // 2. All bits set via `CpuFeatures::guest_view()` -> exact allowlisted names in bit order.
    let all_guest = CpuFeatures {
        hwcap: u64::MAX,
        hwcap2: u64::MAX,
        ..CpuFeatures::default()
    }
    .guest_view();
    let all_features = arm64_features_line(all_guest.hwcap, all_guest.hwcap2);
    assert_eq!(
        all_features,
        "fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp \
         asimdrdm jscvt fcma lrcpc dcpop sha3 sm3 sm4 asimddp sha512 asimdfhm \
         dit uscat ilrcpc flagm dcpodp flagm2 frint i8mm bf16 dgh"
    );
    let tokens: Vec<&str> = all_features.split_whitespace().collect();
    for forbidden in [
        "sve", "sve2", "paca", "pacg", "bti", "mte", "cpuid", "ssbs", "sb", "sme", "rng", "mops",
    ] {
        assert!(
            !tokens.contains(&forbidden),
            "forbidden feature {forbidden:?} leaked into /proc/cpuinfo: {all_features}"
        );
    }

    // 3. Even if unmasked hidden bits are passed directly to `ProcFsConfig`, none are emitted.
    let hidden_hwcap =
        hwcap::CPUID | hwcap::SVE | hwcap::SSBS | hwcap::SB | hwcap::PACA | hwcap::PACG;
    let hidden_hwcap2 =
        hwcap2::SVE2 | hwcap2::RNG | hwcap2::BTI | hwcap2::MTE | hwcap2::SME | hwcap2::MOPS;
    assert_eq!(arm64_features_line(hidden_hwcap, hidden_hwcap2), "");

    // 4. Mixed allowed + hidden bits -> only allowed bits appear, in Linux bit order.
    let mixed = CpuFeatures {
        hwcap: hwcap::FP | hwcap::ASIMD | hwcap::CRC32 | hwcap::ATOMICS | hidden_hwcap,
        hwcap2: hwcap2::FRINT | hwcap2::BF16 | hidden_hwcap2,
        ..CpuFeatures::default()
    }
    .guest_view();
    assert_eq!(
        arm64_features_line(mixed.hwcap, mixed.hwcap2),
        "fp asimd crc32 atomics frint bf16"
    );
}

#[test]
fn fd_owner_proc_omits_retired_description() {
    let env = TestEnv::new();
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    let _proc = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();
    let files = FdTable::new(128);
    env.vfs.register_proc_files(init.tgid, &files);
    let (reader, writer) = env.vfs.create_pipe_files(&env.thread, 0).unwrap();
    let fd = files.alloc_fd(reader.handle(), false).unwrap();
    let name = fd.to_string();
    let path = format!("/proc/1/fd/{fd}");
    let readlink = || {
        env.vfs
            .readlink(&env.thread, env.fs_ctx, path.as_bytes())
            .map(|target| String::from_utf8(target).unwrap())
    };
    let listed = || env.readdir_names(b"/proc/1/fd").unwrap().contains(&name);
    assert!(readlink().unwrap().starts_with("pipe:["));
    assert!(listed());

    // A proc reader copies the slot handle without pinning its description.
    env.vfs.unpin_file(&env.thread, reader);
    assert_eq!((readlink(), listed()), (Err(Errno::ENOENT), false));
    files.remove_fd(fd).unwrap();
    env.vfs.unpin_file(&env.thread, writer);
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
        Errno::EROFS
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
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env.vfs
        .pwrite(&env.thread, &env.fds, fd_multi, EXT - 512, &[0xEE; 1024])
        .unwrap();
    assert_eq!(efs.stats().data_extents_copied_up, 2);
    assert_eq!(efs.stats().data_bytes_copied_up, 2 * EXT);
    // O_APPEND writes at EOF without touching extent 2 (still only 2 copied-up extents!).
    // A separate descriptor: Linux `pwrite` on an `O_APPEND` file also appends.
    let fd_append = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/edge/multi.bin",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, fd_append, b"appended-tail")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_append).unwrap();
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

// ---------------------------------------------------------------------------
// Independent audit regression suite (Findings #1 through #18)
// ---------------------------------------------------------------------------

#[test]
fn audit_1_extentfs_map_shared_persists_across_munmap_and_dentry_eviction() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/mm_evict", 0o755)
        .unwrap();

    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );
    let baseline_frames = pool.live_frames();

    let mut initial = vec![0u8; 3 * PAGE_SIZE];
    initial[..PAGE_SIZE].fill(0x11);
    initial[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    initial[2 * PAGE_SIZE..].fill(0x33);

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"shared.bin", 0o644, &initial);
    for i in 0..8 {
        b.add_file(1, format!("cold_{i}.bin").as_bytes(), 0o644, b"cold");
    }

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/mm_evict",
            b.build(),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(2),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Open `/mm_evict/shared.bin`, map MAP_SHARED, write page 1 ONLY through mmap (never Vfs::write!).
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm_evict/shared.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("Handle<FileContent>");

    let as_h = mm.create_address_space(&env.thread).unwrap();
    let rw = Prot(Prot::READ.0 | Prot::WRITE.0);
    let va = mm
        .mmap_file(&env.thread, as_h, 0, 3 * PAGE_U64, rw, MAP_SHARED, fc, 0)
        .unwrap();
    mm.handle_fault(as_h, va + PAGE_U64, Access::WRITE).unwrap();
    mm.copy_out(as_h, va + PAGE_U64, &[0xAB; 64]).unwrap();

    // Even after snapshot write-protect (which re-marks extents cow_on_write = true),
    // sticky dirtiness MUST still protect the file across munmap + dentry eviction!
    mm.write_protect_file_content(fc).unwrap();
    assert!(mm.file_content_is_dirty(fc));

    // Close FD and unmap completely so pin count and rmap both drop to 0.
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    mm.munmap(&env.thread, as_h, va, 3 * PAGE_U64).unwrap();
    mm.destroy_address_space(&env.thread, as_h).unwrap();

    // Populate extra cold dentries and evict aggressively to budget!
    for i in 0..8 {
        let _ = env
            .vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                format!("/mm_evict/cold_{i}.bin").as_bytes(),
            )
            .unwrap();
    }
    let report = efs.filesystem().evict_to_budget(&mut env.thread);
    assert!(report.evicted_dentries >= 7);
    assert!(efs.filesystem().memory_stats().dentry_live_rows <= 2);

    // Re-open `/mm_evict/shared.bin` after dentry eviction: MAP_SHARED writes MUST persist!
    let fd2 = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/mm_evict/shared.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut read_back = vec![0u8; 3 * PAGE_SIZE];
    let n = env
        .vfs
        .pread(&env.thread, &env.fds, fd2, 0, &mut read_back)
        .unwrap();
    assert_eq!(n, 3 * PAGE_SIZE);
    assert!(read_back[..PAGE_SIZE].iter().all(|&x| x == 0x11));
    assert!(
        read_back[PAGE_SIZE..PAGE_SIZE + 64]
            .iter()
            .all(|&x| x == 0xAB)
    );
    assert!(
        read_back[PAGE_SIZE + 64..2 * PAGE_SIZE]
            .iter()
            .all(|&x| x == 0x22)
    );
    assert!(read_back[2 * PAGE_SIZE..].iter().all(|&x| x == 0x33));
    env.vfs.close(&env.thread, &env.fds, fd2).unwrap();

    // Cleanly unmount and reclaim shared MmManager FileContents.
    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/mm_evict")
        .unwrap();
    efs.unmount(&env.thread).unwrap();
    assert_eq!(pool.live_frames(), baseline_frames);
    drop(efs);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_2_virtual_fs_namespace_mutation_guards_and_attr_store_isolation() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/sys", 0o555)
        .unwrap();

    let _init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let _procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();
    let _sysfs = env
        .vfs
        .mount_sysfs(&env.thread, env.fs_ctx, b"/sys", SysFsConfig::default())
        .unwrap();
    // Child mount onto RDONLY `/sys/fs/cgroup` MUST still succeed!
    let _cgroupfs = env
        .vfs
        .mount_cgroupfs(
            &env.thread,
            env.fs_ctx,
            b"/sys/fs/cgroup",
            CgroupConfig::default(),
        )
        .unwrap();

    // 1. `/sys` (mounted RDONLY): all guest namespace mutations & writable opens return EROFS.
    assert_eq!(
        env.vfs
            .unlink(&env.thread, env.fs_ctx, b"/sys/devices/system/cpu/online")
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/sys/newdir", 0o755)
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .rmdir(&env.thread, env.fs_ctx, b"/sys/devices")
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .symlink(&env.thread, env.fs_ctx, b"/x", b"/sys/sym")
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .link(
                &env.thread,
                env.fs_ctx,
                b"/sys/devices/system/cpu/online",
                b"/sys/online_link"
            )
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .rename(
                &env.thread,
                env.fs_ctx,
                b"/sys/devices/system/cpu/online",
                b"/sys/devices/system/cpu/online2",
                0
            )
            .unwrap_err(),
        Errno::EROFS
    );
    assert_eq!(
        env.vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/sys/created",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644
            )
            .unwrap_err(),
        Errno::EROFS
    );

    // 2. `/proc`: all guest namespace mutations return EACCES while virtual files stay intact.
    assert_eq!(
        env.vfs
            .unlink(&env.thread, env.fs_ctx, b"/proc/cpuinfo")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/proc/newdir", 0o755)
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .rmdir(&env.thread, env.fs_ctx, b"/proc/1")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .symlink(&env.thread, env.fs_ctx, b"/x", b"/proc/sym")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .link(&env.thread, env.fs_ctx, b"/proc/cpuinfo", b"/proc/cpu2")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .rename(&env.thread, env.fs_ctx, b"/proc/cpuinfo", b"/proc/moved", 0)
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/proc/evil_create",
                OpenFlags::RDWR | OpenFlags::CREAT,
                0o644
            )
            .unwrap_err(),
        Errno::EACCES
    );

    // 3. `/sys/fs/cgroup`: guest namespace mutations return EACCES, while writing existing
    //    control files (even with O_TRUNC) still succeeds!
    assert_eq!(
        env.vfs
            .unlink(&env.thread, env.fs_ctx, b"/sys/fs/cgroup/memory.max")
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/sys/fs/cgroup/sub", 0o755)
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .rename(
                &env.thread,
                env.fs_ctx,
                b"/sys/fs/cgroup/memory.max",
                b"/sys/fs/cgroup/moved",
                0
            )
            .unwrap_err(),
        Errno::EACCES
    );
    assert_eq!(
        env.vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/sys/fs/cgroup/new_file",
                OpenFlags::WRONLY | OpenFlags::CREAT,
                0o644
            )
            .unwrap_err(),
        Errno::EACCES
    );

    // Verify `/proc/cpuinfo`, `/sys/devices/system/cpu/online`, and `/sys/fs/cgroup/memory.max`
    // are 100% intact and writable cgroup control files still accept `O_WRONLY | O_TRUNC`.
    assert!(
        env.read_to_string(b"/proc/cpuinfo")
            .unwrap()
            .contains("processor")
    );
    assert_eq!(
        env.read_to_string(b"/sys/devices/system/cpu/online")
            .unwrap(),
        "0\n"
    );
    let cg_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/sys/fs/cgroup/memory.max",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    env.vfs
        .write(&env.thread, &env.fds, cg_fd, b"33554432\n")
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, cg_fd).unwrap();
    assert_eq!(
        env.read_to_string(b"/sys/fs/cgroup/memory.max").unwrap(),
        "33554432\n"
    );

    // 4. Direct AttrFsBacking FileKind isolation check: freeing a non-ATTR (FileKind::REGULAR)
    //    inode whose backend_id aliases a live AttrFileStore node MUST NOT unregister that node!
    let isolated_tree = AttrTree::new(
        Arc::clone(&env.quiescence),
        &env.thread,
        "test_attr",
        Arc::clone(env.vfs.attr_store()),
    )
    .unwrap();
    let (_, attr_inode) = isolated_tree
        .add_file(
            &env.thread,
            b"/keep",
            ReadOnlyAttr::new(|_ctx, out| {
                out.extend_from_slice(b"intact\n");
                Ok(())
            }),
        )
        .unwrap();
    let live_attr_node_id = isolated_tree
        .filesystem()
        .read_inode_meta(attr_inode)
        .unwrap()
        .backend_id;
    assert!(env.vfs.attr_store().get_node(live_attr_node_id).is_some());

    // Internal `create_entry` of a FileKind::REGULAR inode with colliding `backend_id` + unlink:
    let reg_spec = CreateInodeSpec::regular(0o644, live_attr_node_id);
    let root_d = isolated_tree.filesystem().root_dentry();
    let _ = isolated_tree
        .filesystem()
        .create_entry(&env.thread, root_d, b"reg_collider", &reg_spec, false)
        .unwrap();
    isolated_tree
        .filesystem()
        .unlink(&env.thread, root_d, b"reg_collider")
        .unwrap();
    // The live ATTR node MUST still be registered!
    assert!(env.vfs.attr_store().get_node(live_attr_node_id).is_some());
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_3_5_9_extentfs_concurrent_eviction_relookup_rename_unlink_and_hardlinks() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/hl", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/race", 0o755)
        .unwrap();

    // Part A (Finding 9): Concurrent cold lookup of 32 hardlink pairs in different dirs
    // must ALWAYS deduplicate to a SINGLE live `Handle<Inode>` per base `ino`!
    const PAIRS: usize = 32;
    let mut b_hl = MemoryImageBuilder::new();
    let d1 = b_hl.add_dir(1, b"d1", 0o755);
    let d2 = b_hl.add_dir(1, b"d2", 0o755);
    for i in 0..PAIRS {
        let name = format!("f{i}");
        let ino = b_hl.add_file(d1, name.as_bytes(), 0o644, format!("pair-{i}").as_bytes());
        b_hl.add_hardlink(d2, name.as_bytes(), ino);
    }
    let efs_hl = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/hl",
            b_hl.build(),
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();

    for i in 0..PAIRS {
        let barrier = Arc::new(Barrier::new(2));
        let v1 = Arc::clone(&env.vfs);
        let q1 = Arc::clone(&env.quiescence);
        let b1 = Arc::clone(&barrier);
        let fs_ctx = env.fs_ctx;
        let p1 = format!("/hl/d1/f{i}").into_bytes();
        let t1 = thread::spawn(move || {
            let thr = q1.register();
            b1.wait();
            let pp = v1
                .lookup_path(&thr, fs_ctx, &p1, rvisor_kernel_fs::LookupFlags::EMPTY)
                .unwrap();
            let ih = pp.inode;
            v1.unpin_path(&thr, pp);
            ih
        });
        let p2 = format!("/hl/d2/f{i}").into_bytes();
        barrier.wait();
        let pp2 = env
            .vfs
            .lookup_path(
                &env.thread,
                fs_ctx,
                &p2,
                rvisor_kernel_fs::LookupFlags::EMPTY,
            )
            .unwrap();
        let ih2 = pp2.inode;
        env.vfs.unpin_path(&env.thread, pp2);
        let ih1 = t1.join().unwrap();
        assert_eq!(
            ih1, ih2,
            "concurrent cold lookup of base hardlinks for pair {i} allocated distinct Handle<Inode>"
        );
    }
    // Root + d1 + d2 + PAIRS unique file inodes (never 2 * PAIRS!).
    assert_eq!(
        efs_hl.filesystem().memory_stats().inode_live_rows,
        3 + PAIRS
    );

    // Part B (Findings 3 & 5): Concurrent eviction racing with `rename(RENAME_NOREPLACE)`,
    // `unlink`, and `open/read` re-lookup!
    let mut b_race = MemoryImageBuilder::new();
    b_race.add_file(1, b"dest_keep", 0o644, b"MUST_NOT_BE_REPLACED");
    b_race.add_file(1, b"src_keep", 0o644, b"SRC_DATA");
    for i in 0..16 {
        b_race.add_file(
            1,
            format!("read_{i}").as_bytes(),
            0o644,
            format!("payload-{i:04}").as_bytes(),
        );
        b_race.add_file(
            1,
            format!("unlink_{i}").as_bytes(),
            0o644,
            b"to-be-unlinked",
        );
    }

    let efs_race = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/race",
            b_race.build(),
            new_standalone_host(),
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(4),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_ev = Arc::clone(&stop);
    let fs_ev = efs_race.filesystem();
    let q_ev = Arc::clone(&env.quiescence);
    let evictor = thread::spawn(move || {
        let thr = q_ev.register();
        while !stop_ev.load(Ordering::Acquire) {
            let _ = fs_ev.evict_unpinned(&thr, 32);
            thread::yield_now();
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Worker 1: repeatedly attempt `rename(RENAME_NOREPLACE)` over `dest_keep` under eviction!
    let v_ren = Arc::clone(&env.vfs);
    let q_ren = Arc::clone(&env.quiescence);
    let ctx_ren = env.fs_ctx;
    let renamer = thread::spawn(move || {
        let thr = q_ren.register();
        for _ in 0..200 {
            let err = v_ren
                .rename(
                    &thr,
                    ctx_ren,
                    b"/race/src_keep",
                    b"/race/dest_keep",
                    RENAME_NOREPLACE,
                )
                .unwrap_err();
            assert_eq!(
                err,
                Errno::EEXIST,
                "RENAME_NOREPLACE raced with eviction and failed with {err:?}"
            );
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Worker 2: repeatedly open/read/close base files racing against `evict_unpinned` (Finding 3).
    let v_rd = Arc::clone(&env.vfs);
    let q_rd = Arc::clone(&env.quiescence);
    let ctx_rd = env.fs_ctx;
    let reader = thread::spawn(move || {
        let thr = q_rd.register();
        let fds = FdTable::new(64);
        let mut buf = [0u8; 32];
        for round in 0..200 {
            let idx = round % 16;
            let path = format!("/race/read_{idx}");
            let expected = format!("payload-{idx:04}");
            let fd = v_rd
                .open(&thr, ctx_rd, &fds, path.as_bytes(), OpenFlags::RDONLY, 0)
                .unwrap();
            let n = v_rd.read(&thr, &fds, fd, &mut buf).unwrap();
            assert_eq!(&buf[..n], expected.as_bytes());
            v_rd.close(&thr, &fds, fd).unwrap();
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Main thread: unlink all 16 `unlink_*` files while eviction hammers the same mount (Finding 5).
    for i in 0..16 {
        let path = format!("/race/unlink_{i}");
        env.vfs
            .unlink(&env.thread, env.fs_ctx, path.as_bytes())
            .unwrap();
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, path.as_bytes())
                .unwrap_err(),
            Errno::ENOENT
        );
    }

    renamer.join().unwrap();
    reader.join().unwrap();
    stop.store(true, Ordering::Release);
    evictor.join().unwrap();

    // `dest_keep` and `src_keep` MUST both still exist untouched.
    assert_eq!(
        env.read_to_string(b"/race/dest_keep").unwrap(),
        "MUST_NOT_BE_REPLACED"
    );
    assert_eq!(env.read_to_string(b"/race/src_keep").unwrap(), "SRC_DATA");

    // Part C (Finding 10): `O_CREAT` publishes `Handle<FileContent>` atomically and
    // concurrent writes + truncates keep `stat().size` synchronized with `FileContent::size`.
    let created_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/race/atomic_new.bin",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644,
        )
        .unwrap();
    let created_fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, created_fd)
        .unwrap();
    assert!(created_fc.is_some());
    env.vfs.close(&env.thread, &env.fds, created_fd).unwrap();

    let v_w1 = Arc::clone(&env.vfs);
    let q_w1 = Arc::clone(&env.quiescence);
    let ctx_w1 = env.fs_ctx;
    let t_write = thread::spawn(move || {
        let thr = q_w1.register();
        let fds = FdTable::new(16);
        let fd = v_w1
            .open(
                &thr,
                ctx_w1,
                &fds,
                b"/race/atomic_new.bin",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        for i in 1..=64u64 {
            let payload = vec![0x5A; (i * 64) as usize];
            let _ = v_w1.pwrite(&thr, &fds, fd, 0, &payload).unwrap();
        }
        v_w1.close(&thr, &fds, fd).unwrap();
    });
    for i in 1..=64u64 {
        env.vfs
            .truncate(&env.thread, env.fs_ctx, b"/race/atomic_new.bin", i * 32)
            .unwrap();
    }
    t_write.join().unwrap();

    let st_final = env
        .vfs
        .stat(&env.thread, env.fs_ctx, b"/race/atomic_new.bin")
        .unwrap();
    let fd_chk = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/race/atomic_new.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let seek_end = env
        .vfs
        .lseek(&env.thread, &env.fds, fd_chk, SeekFrom::End(0))
        .unwrap();
    env.vfs.close(&env.thread, &env.fds, fd_chk).unwrap();
    assert_eq!(st_final.size, seek_end);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_4_procfs_static_pid_attr_nodes_bounded_o1() {
    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();

    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                max_cached_dentries: 48,
                ..ProcFsConfig::default()
            },
        )
        .unwrap();

    let baseline_attr_nodes = env.vfs.attr_store().active_node_count();
    assert_eq!(procfs.dynamic_attr_node_count(), 0);

    let mut deferred = DeferredList::new();
    for _ in 0..40 {
        let child = env
            .tasks
            .fork_process(&init.owner, ForkOptions::default(), &env.thread)
            .unwrap();
        let pid = child.tgid;
        for file in [
            "stat",
            "status",
            "comm",
            "cmdline",
            "maps",
            "limits",
            "mounts",
            "cgroup",
            "oom_score_adj",
        ] {
            let path = format!("/proc/{pid}/{file}");
            let _ = env.read_to_string(path.as_bytes()).unwrap();
        }
        env.write_all(format!("/proc/{pid}/comm").as_bytes(), b"worker\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(format!("/proc/{pid}/comm").as_bytes())
                .unwrap(),
            "worker\n"
        );
        env.write_all(format!("/proc/{pid}/oom_score_adj").as_bytes(), b"42\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(format!("/proc/{pid}/oom_score_adj").as_bytes())
                .unwrap(),
            "42\n"
        );

        let _ = env
            .tasks
            .exit_task_with_status(child.owner, ExitStatus::Normal(0), &env.thread);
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
    assert_eq!(procfs.dynamic_attr_node_count(), 0);
    assert_eq!(
        env.vfs.attr_store().active_node_count(),
        baseline_attr_nodes,
        "AttrFileStore node count must remain strictly O(1) across process churn"
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_6_standalone_host_mid_page_truncate_shrink_and_grow_zeroes_tail() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/trunc", 0o755)
        .unwrap();

    let mut b = MemoryImageBuilder::new();
    let payload = vec![0xAA; 2 * PAGE_SIZE];
    b.add_file(1, b"data.bin", 0o644, &payload);

    let _efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/trunc",
            b.build(),
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();

    // Do NOT read page 0 beforehand (remains uncached in StandaloneFileContentHost!).
    // Shrink mid-page to 100 bytes, then grow back to 2 full pages.
    env.vfs
        .truncate(&env.thread, env.fs_ctx, b"/trunc/data.bin", 100)
        .unwrap();
    env.vfs
        .truncate(&env.thread, env.fs_ctx, b"/trunc/data.bin", 2 * PAGE_U64)
        .unwrap();

    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/trunc/data.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let mut out = vec![0xFFu8; 2 * PAGE_SIZE];
    let n = env
        .vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut out)
        .unwrap();
    assert_eq!(n, 2 * PAGE_SIZE);
    assert!(out[..100].iter().all(|&x| x == 0xAA));
    assert!(
        out[100..].iter().all(|&x| x == 0x00),
        "bytes past mid-page shrink point must read as zero, never resurrected base bytes"
    );

    // Subsequent write within `[0..10]` must also keep `[100..]` zeroed.
    env.vfs
        .pwrite(&env.thread, &env.fds, fd, 0, &[0xBB; 10])
        .unwrap();
    let n2 = env
        .vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut out)
        .unwrap();
    assert_eq!(n2, 2 * PAGE_SIZE);
    assert!(out[..10].iter().all(|&x| x == 0xBB));
    assert!(out[10..100].iter().all(|&x| x == 0xAA));
    assert!(out[100..].iter().all(|&x| x == 0x00));
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_7_extentfs_unlink_modified_base_reclaims_frames_and_unmount_cleans_mm() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/reclaim", 0o755)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/reclaim_mm", 0o755)
        .unwrap();

    // Part A: Unlinking a modified/copied-up base file (`nlink == 0`) immediately reclaims
    // its `FileContent`, `ExtentFileStore` handle, and `ExtentPool` frames (`live_frames == 0`).
    let pool = Arc::new(ExtentPool::new());
    let host = StandaloneFileContentHost::new(Arc::clone(&pool));
    let mut b = MemoryImageBuilder::new();
    let ino = b.add_file(1, b"big.bin", 0o644, &vec![0x33; 4 * PAGE_SIZE]);

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/reclaim",
            b.build(),
            host,
            ExtentFsConfig::default(),
        )
        .unwrap();

    env.write_all(b"/reclaim/big.bin", b"modified-base-data")
        .unwrap();
    assert!(pool.live_frames() > 0);
    assert!(efs.file_content_for_ino(ino).is_some());
    assert!(env.vfs.extent_store().active_file_count() > 0);

    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/reclaim/big.bin")
        .unwrap();
    assert_eq!(
        pool.live_frames(),
        0,
        "unlinking a modified base file (nlink == 0) must reclaim all ExtentPool frames"
    );
    assert!(efs.file_content_for_ino(ino).is_none());
    assert_eq!(env.vfs.extent_store().active_file_count(), 0);

    // Part B: `ExtentFs::unmount(&thread)` cleans up all remaining `FileContent` rows in a
    // shared `MmManager` when a mount with dirty base/overlay files is unmounted.
    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let mm_pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&mm_pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );
    let mm_baseline_frames = mm_pool.live_frames();

    let mut b2 = MemoryImageBuilder::new();
    b2.add_file(1, b"stay.bin", 0o644, &vec![0x77; 2 * PAGE_SIZE]);
    let efs_mm = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/reclaim_mm",
            b2.build(),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
            ExtentFsConfig::default(),
        )
        .unwrap();
    env.write_all(b"/reclaim_mm/stay.bin", b"dirty-on-mm")
        .unwrap();
    assert!(mm_pool.live_frames() > mm_baseline_frames);

    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/reclaim_mm")
        .unwrap();
    efs_mm.unmount(&env.thread).unwrap();
    assert_eq!(mm_pool.live_frames(), mm_baseline_frames);
    drop(efs_mm);
    drop(mm);
    assert_eq!(mm_pool.live_frames(), 0);
    assert_eq!(env.vfs.extent_store().active_file_count(), 0);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_8_extentfs_write_preserves_concurrent_map_shared_page_in_same_unit() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/copyup_mm", 0o755)
        .unwrap();

    let mm_tables = TableSet::new(Arc::clone(&env.quiescence));
    let pool = Arc::new(ExtentPool::new());
    let platform = TestPlatform::new();
    let mm = Arc::new(
        MmManager::new(
            &mm_tables,
            Arc::clone(&pool),
            Arc::clone(&platform),
            MmConfig::default(),
        )
        .expect("MmManager"),
    );
    let baseline_frames = pool.live_frames();

    // 4-page single extent (`16 KiB`): pages 0..4 have distinct base bytes.
    let mut initial = vec![0u8; 4 * PAGE_SIZE];
    initial[..PAGE_SIZE].fill(0x11);
    initial[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    initial[2 * PAGE_SIZE..3 * PAGE_SIZE].fill(0x33);
    initial[3 * PAGE_SIZE..].fill(0x44);

    let mut b = MemoryImageBuilder::new();
    b.add_file(1, b"unit.bin", 0o644, &initial);

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/copyup_mm",
            b.build(),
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
            b"/copyup_mm/unit.bin",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("FileContent");

    let as_h = mm.create_address_space(&env.thread).unwrap();
    let rw = Prot(Prot::READ.0 | Prot::WRITE.0);
    let va = mm
        .mmap_file(&env.thread, as_h, 0, 4 * PAGE_U64, rw, MAP_SHARED, fc, 0)
        .unwrap();

    // Dirty page 2 via MAP_SHARED BEFORE any Vfs::pwrite on the unit.
    mm.handle_fault(as_h, va + 2 * PAGE_U64, Access::WRITE)
        .unwrap();
    mm.copy_out(as_h, va + 2 * PAGE_U64, &1u64.to_le_bytes())
        .unwrap();

    // Concurrently hammer monotonic u64 stores onto already-writable MAP_SHARED page 2
    // while the main thread triggers copy-up of the same CopyUpUnit via pwrite to page 0!
    let barrier = Arc::new(Barrier::new(2));
    let b_bg = Arc::clone(&barrier);
    let mm_bg = Arc::clone(&mm);
    let bg = thread::spawn(move || {
        b_bg.wait();
        for seq in 2u64..=2000 {
            mm_bg
                .copy_out(as_h, va + 2 * PAGE_U64, &seq.to_le_bytes())
                .unwrap();
        }
    });

    barrier.wait();
    env.vfs
        .pwrite(&env.thread, &env.fds, fd, 0, &[0x99; 32])
        .unwrap();
    bg.join().unwrap();

    // Page 2 MUST hold final sequence `2000` (never clobbered by copy-up of page 0!),
    // while pages 0, 1, 3 hold expected pwrite/base bytes!
    let mut seq_bytes = [0u8; 8];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 2 * PAGE_U64, &mut seq_bytes)
        .unwrap();
    assert_eq!(u64::from_le_bytes(seq_bytes), 2000);

    let mut page0 = [0u8; 32];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 0, &mut page0)
        .unwrap();
    assert!(page0.iter().all(|&x| x == 0x99));

    let mut page1 = [0u8; 16];
    env.vfs
        .pread(&env.thread, &env.fds, fd, PAGE_U64, &mut page1)
        .unwrap();
    assert!(page1.iter().all(|&x| x == 0x22));

    let mut page3 = [0u8; 16];
    env.vfs
        .pread(&env.thread, &env.fds, fd, 3 * PAGE_U64, &mut page3)
        .unwrap();
    assert!(page3.iter().all(|&x| x == 0x44));

    // Only the 3 non-writable pages (0, 1, 3) were copied up — page 2 was skipped!
    assert_eq!(efs.stats().data_extents_copied_up, 1);
    assert_eq!(efs.stats().data_bytes_copied_up, 3 * PAGE_U64);

    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    mm.munmap(&env.thread, as_h, va, 4 * PAGE_U64).unwrap();
    mm.destroy_address_space(&env.thread, as_h).unwrap();
    env.vfs
        .umount_at(&env.thread, env.fs_ctx, b"/copyup_mm")
        .unwrap();
    efs.unmount(&env.thread).unwrap();
    assert_eq!(pool.live_frames(), baseline_frames);
    drop(efs);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_12_18_cgroupfs_multi_watcher_memory_events_pri_and_atomic_cpu_max() {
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

    // Open TWO independent FDs watching `/sys/fs/cgroup/memory.events`!
    let ev_fd1 = env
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
    let ev_fd2 = env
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

    let ep1 = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    let ep2 = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep1,
            EPOLL_CTL_ADD,
            ev_fd1,
            Some(EpollEvent {
                events: EPOLLPRI,
                data: 1,
            }),
        )
        .unwrap();
    env.vfs
        .epoll_ctl(
            &env.thread,
            &env.fds,
            ep2,
            EPOLL_CTL_ADD,
            ev_fd2,
            Some(EpollEvent {
                events: EPOLLPRI,
                data: 2,
            }),
        )
        .unwrap();

    // Neither watcher sees PRI before any event fires.
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd1)
            .unwrap()
            .contains(PollEvents::PRI)
    );
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd2)
            .unwrap()
            .contains(PollEvents::PRI)
    );

    // Fire a single memory event -> BOTH independent watchers MUST observe EPOLLPRI/POLLPRI!
    let _ = ctrl.record_memory_event(MemoryEventKind::Max);
    let now_dl = env.tasks.clock_rebase().now_nanos(ClockId::Monotonic);
    let mut out = [EpollEvent::default(); 2];
    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep1,
                &mut out,
                Some(Deadline::new(ClockId::Monotonic, now_dl)),
                &task.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_ne!(out[0].events & EPOLLPRI, 0);

    // Watcher 1 reads at offset 0 -> re-arms ONLY watcher 1!
    let mut buf = [0u8; 256];
    let n1 = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd1, &mut buf)
        .unwrap();
    assert!(
        core::str::from_utf8(&buf[..n1])
            .unwrap()
            .contains("max 1\n")
    );
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd1)
            .unwrap()
            .contains(PollEvents::PRI)
    );

    // Watcher 2 has NOT read yet -> MUST STILL observe BOTH `poll(POLLPRI)` and `epoll(EPOLLPRI)`!
    let mut pfds = [PollFd {
        fd: ev_fd2 as i32,
        events: PollEvents::PRI.bits() as u16,
        revents: 0,
    }];
    assert_eq!(
        env.vfs
            .poll_fds(
                &env.fds,
                &mut pfds,
                Some(Deadline::new(ClockId::Monotonic, now_dl)),
                &task.owner,
                &mut env.thread,
            )
            .unwrap(),
        PollOutcome::Ready(1)
    );
    assert_ne!(pfds[0].revents & (PollEvents::PRI.bits() as u16), 0);

    assert_eq!(
        env.vfs
            .epoll_wait(
                &env.fds,
                ep2,
                &mut out,
                Some(Deadline::new(ClockId::Monotonic, now_dl)),
                &task.owner,
                &mut env.thread,
            )
            .unwrap(),
        EpollWaitOutcome::Ready(1)
    );
    assert_ne!(out[0].events & EPOLLPRI, 0);

    // Once watcher 2 reads at offset 0, watcher 2 is re-armed too!
    let n2 = env
        .vfs
        .read(&env.thread, &env.fds, ev_fd2, &mut buf)
        .unwrap();
    assert!(
        core::str::from_utf8(&buf[..n2])
            .unwrap()
            .contains("max 1\n")
    );
    assert!(
        !env.vfs
            .poll_readiness(&env.thread, &env.fds, ev_fd2)
            .unwrap()
            .contains(PollEvents::PRI)
    );

    env.vfs.close(&env.thread, &env.fds, ep1).unwrap();
    env.vfs.close(&env.thread, &env.fds, ep2).unwrap();
    env.vfs.close(&env.thread, &env.fds, ev_fd1).unwrap();
    env.vfs.close(&env.thread, &env.fds, ev_fd2).unwrap();

    // Finding 18: atomic single-token vs two-token `cpu.max` writes under single lock.
    env.write_all(b"/sys/fs/cgroup/cpu.max", b"50000 200000\n")
        .unwrap();
    assert_eq!(
        ctrl.cpu_max(),
        CgroupCpuMax {
            quota_us: CgroupLimit::Value(50_000),
            period_us: 200_000,
        }
    );
    env.write_all(b"/sys/fs/cgroup/cpu.max", b"max\n").unwrap();
    assert_eq!(
        ctrl.cpu_max(),
        CgroupCpuMax {
            quota_us: CgroupLimit::Max,
            period_us: 200_000,
        }
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_13_14_15_16_17_procfs_comm_fd_deleted_meminfo_and_extentfs_validation() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/tmp", 0o755)
        .unwrap();

    // Finding 13: extreme/saturating memory stats never overflow `/proc/meminfo`.
    struct SaturatingStats;
    impl ProcSystemStats for SaturatingStats {
        fn memory_snapshot(&self) -> ProcMemorySnapshot {
            ProcMemorySnapshot {
                total_bytes: u64::MAX,
                free_bytes: 0,
                available_bytes: u64::MAX,
                buffers_bytes: u64::MAX,
                cached_bytes: u64::MAX,
                slab_bytes: u64::MAX,
                swap_total_bytes: 0,
                swap_free_bytes: 0,
            }
        }
    }

    let _init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(
            &env.thread,
            env.fs_ctx,
            b"/proc",
            ProcFsConfig {
                system_stats: Some(Arc::new(SaturatingStats)),
                ..ProcFsConfig::default()
            },
        )
        .unwrap();
    let reg = procfs.process_registry().expect("default registry");

    let meminfo = env.read_to_string(b"/proc/meminfo").unwrap();
    assert!(meminfo.contains("AnonPages:"));

    // Finding 14: embedded `\n`, `\r`, `\0` in `/proc/<pid>/comm` are sanitized (truncated)
    // so `/proc/<pid>/stat` and `/proc/<pid>/status` cannot be injected!
    for (raw, expected) in [
        (&b"evil\nState:\tZ\n"[..], "evil"),
        (&b"cr_name\rInjected"[..], "cr_name"),
        (&b"nul_name\0Extra"[..], "nul_name"),
        (&b"\nonly_newline"[..], "rvisor"),
    ] {
        env.write_all(b"/proc/1/comm", raw).unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/1/comm").unwrap(),
            format!("{expected}\n")
        );
        let status = env.read_to_string(b"/proc/1/status").unwrap();
        assert!(status.starts_with(&format!("Name:\t{expected}\n")));
        assert_eq!(
            status.lines().filter(|l| l.starts_with("State:")).count(),
            1,
            "status must not contain injected State: lines: {status}"
        );
        let stat_line = env.read_to_string(b"/proc/1/stat").unwrap();
        assert_eq!(stat_line.lines().count(), 1);
        assert!(stat_line.contains(&format!("({expected})")));
    }

    // Finding 15: `set_custom_fd` rejects `fd >= (1 << 24)` so inode encoding cannot alias.
    assert_eq!(
        reg.set_custom_fd(1, 1 << 24, "pipe:[99]").unwrap_err(),
        Errno::EINVAL
    );
    assert!(reg.set_custom_fd(1, MAX_PROC_FD, "pipe:[77]").is_ok());
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/1/fd/{MAX_PROC_FD}").as_bytes()
            )
            .unwrap(),
        b"pipe:[77]"
    );

    // Finding 16: `readlink("/proc/<pid>/fd/<n>")` appends `" (deleted)"` for unlinked open files!
    let proc_fds = Arc::new(FdTable::new(32));
    reg.set_fd_table(1, Arc::clone(&proc_fds));
    let open_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &proc_fds,
            b"/tmp/del_target.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/1/fd/{open_fd}").as_bytes()
            )
            .unwrap(),
        b"/tmp/del_target.txt"
    );
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/tmp/del_target.txt")
        .unwrap();
    assert_eq!(
        env.vfs
            .readlink(
                &env.thread,
                env.fs_ctx,
                format!("/proc/1/fd/{open_fd}").as_bytes()
            )
            .unwrap(),
        b"/tmp/del_target.txt (deleted)"
    );
    env.vfs.close(&env.thread, &proc_fds, open_fd).unwrap();

    // Finding 17: Defensive ExtentImageSource validation (unsorted extents sorted cleanly;
    // overlapping extents and out-of-range image inode IDs rejected with EIO!).
    struct CustomImage {
        root_id: u64,
        child_id: u64,
        extents: Vec<ImageExtentDesc>,
        blob: Vec<u8>,
    }
    impl ExtentImageSource for CustomImage {
        fn root_inode(&self) -> u64 {
            self.root_id
        }
        fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
            if parent_id == self.root_id && name == b"f" {
                Ok(Some(self.child_id))
            } else {
                Ok(None)
            }
        }
        fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
            if dir_id == self.root_id {
                Ok(vec![ImageDirEntry {
                    name: b"f".to_vec(),
                    inode_id: self.child_id,
                    d_type: 8,
                }])
            } else {
                Ok(Vec::new())
            }
        }
        fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
            if id == self.root_id {
                Ok(Some(ImageInodeInfo {
                    id,
                    mode: S_IFDIR | 0o755,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_ns: 0,
                    nlink: 2,
                    rdev: 0,
                }))
            } else if id == self.child_id {
                Ok(Some(ImageInodeInfo {
                    id,
                    mode: S_IFREG | 0o644,
                    uid: 0,
                    gid: 0,
                    size: 2 * PAGE_U64,
                    mtime_ns: 0,
                    nlink: 1,
                    rdev: 0,
                }))
            } else {
                Ok(None)
            }
        }
        fn read_symlink(&self, _id: u64) -> Result<Vec<u8>, Errno> {
            Err(Errno::EINVAL)
        }
        fn file_extents(&self, _id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
            Ok(self.extents.clone())
        }
        fn read_blob_range(
            &self,
            _blob_id: ImageBlobId,
            offset: u64,
            dst: &mut [u8],
        ) -> Result<usize, Errno> {
            let off = offset as usize;
            if off >= self.blob.len() {
                return Ok(0);
            }
            let n = (self.blob.len() - off).min(dst.len());
            dst[..n].copy_from_slice(&self.blob[off..off + n]);
            Ok(n)
        }
    }

    // 17a. Unsorted non-overlapping extents work cleanly after defensive sort!
    let mut blob = vec![0x11u8; PAGE_SIZE];
    blob.extend(vec![0x22u8; PAGE_SIZE]);
    let unsorted_img = Arc::new(CustomImage {
        root_id: 1,
        child_id: 2,
        extents: vec![
            ImageExtentDesc {
                file_offset: PAGE_U64,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: PAGE_U64,
            },
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: 0,
            },
        ],
        blob: blob.clone(),
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_unsorted", 0o755)
        .unwrap();
    let _efs_u = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_unsorted",
            unsorted_img,
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    let fd_u = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/img_unsorted/f",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut u_buf = vec![0u8; 2 * PAGE_SIZE];
    assert_eq!(
        env.vfs
            .pread(&env.thread, &env.fds, fd_u, 0, &mut u_buf)
            .unwrap(),
        2 * PAGE_SIZE
    );
    assert!(u_buf[..PAGE_SIZE].iter().all(|&x| x == 0x11));
    assert!(u_buf[PAGE_SIZE..].iter().all(|&x| x == 0x22));
    env.vfs.close(&env.thread, &env.fds, fd_u).unwrap();

    // 17b. Overlapping extents rejected with EIO!
    let overlap_img = Arc::new(CustomImage {
        root_id: 1,
        child_id: 2,
        extents: vec![
            ImageExtentDesc {
                file_offset: 0,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: 0,
            },
            ImageExtentDesc {
                file_offset: PAGE_U64 / 2,
                len: PAGE_U64,
                blob_id: ImageBlobId::from_u64(1),
                blob_offset: 0,
            },
        ],
        blob: blob.clone(),
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_overlap", 0o755)
        .unwrap();
    let _efs_o = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_overlap",
            overlap_img,
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/img_overlap/f")
            .unwrap_err(),
        Errno::EIO
    );

    // 17c. Out-of-range base inode IDs (`>= OVERLAY_INO_BASE = 1 << 48`) rejected with EIO!
    let bad_root_img = Arc::new(CustomImage {
        root_id: 1u64 << 48,
        child_id: 2,
        extents: Vec::new(),
        blob: Vec::new(),
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_badroot", 0o755)
        .unwrap();
    assert!(
        env.vfs
            .mount_extentfs(
                &env.thread,
                env.fs_ctx,
                b"/img_badroot",
                bad_root_img,
                new_standalone_host(),
                ExtentFsConfig::default(),
            )
            .is_err()
    );

    let bad_child_img = Arc::new(CustomImage {
        root_id: 1,
        child_id: 1u64 << 48,
        extents: Vec::new(),
        blob,
    });
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/img_badchild", 0o755)
        .unwrap();
    let _efs_bc = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/img_badchild",
            bad_child_img,
            new_standalone_host(),
            ExtentFsConfig::default(),
        )
        .unwrap();
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/img_badchild/f")
            .unwrap_err(),
        Errno::EIO
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn audit_residual_cold_lookup_vs_unlink_rename_no_resurrection_or_leak() {
    use rvisor_kernel_core::kind::FileContent;
    use rvisor_kernel_mm::FileBacking;

    struct HookedFileContentHost {
        inner: Arc<StandaloneFileContentHost>,
        arm_file_size_pause: AtomicBool,
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl FileContentHost for HookedFileContentHost {
        fn create_file_content(
            &self,
            thread: &RegisteredThread,
            size: u64,
            backing: Option<Arc<dyn FileBacking>>,
        ) -> Result<Handle<FileContent>, Errno> {
            self.inner.create_file_content(thread, size, backing)
        }
        fn read_file(
            &self,
            fc: Handle<FileContent>,
            offset: u64,
            dst: &mut [u8],
        ) -> Result<usize, Errno> {
            self.inner.read_file(fc, offset, dst)
        }
        fn write_file(
            &self,
            fc: Handle<FileContent>,
            offset: u64,
            src: &[u8],
        ) -> Result<usize, Errno> {
            self.inner.write_file(fc, offset, src)
        }
        fn truncate_file(&self, fc: Handle<FileContent>, new_size: u64) -> Result<(), Errno> {
            self.inner.truncate_file(fc, new_size)
        }
        fn file_size(&self, fc: Handle<FileContent>) -> Result<u64, Errno> {
            if self.arm_file_size_pause.swap(false, Ordering::AcqRel) {
                self.entered.wait();
                self.release.wait();
            }
            self.inner.file_size(fc)
        }
        fn is_page_dirty_writable(&self, fc: Handle<FileContent>, file_page: u64) -> bool {
            self.inner.is_page_dirty_writable(fc, file_page)
        }
        fn has_dirty_pages(&self, fc: Handle<FileContent>) -> bool {
            self.inner.has_dirty_pages(fc)
        }
        fn resident_page_runs(
            &self,
            fc: Handle<FileContent>,
        ) -> Result<Vec<(u64, u64, bool)>, Errno> {
            self.inner.resident_page_runs(fc)
        }
        fn destroy_file_content(
            &self,
            thread: &RegisteredThread,
            fc: Handle<FileContent>,
        ) -> Result<(), Errno> {
            self.inner.destroy_file_content(thread, fc)
        }
        fn release_file_content(&self, thread: &RegisteredThread, fc: Handle<FileContent>) {
            self.inner.release_file_content(thread, fc)
        }
    }

    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/resurrect", 0o755)
        .unwrap();

    // Part A: Deterministic cold-lookup pause right after `get_or_create_base_file`
    // (`in_flight_lookups == 1`) and before `parent_guard`, while `unlink` installs a
    // whiteout and drops `nlink == 0` on an evicted dirty base file.
    let pool = Arc::new(ExtentPool::new());
    let inner_host = StandaloneFileContentHost::new(Arc::clone(&pool));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let hooked_host = Arc::new(HookedFileContentHost {
        inner: Arc::clone(&inner_host),
        arm_file_size_pause: AtomicBool::new(false),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });

    let mut b = MemoryImageBuilder::new();
    let dirty_ino = b.add_file(1, b"dirty_race.bin", 0o644, &vec![0x42u8; 2 * PAGE_SIZE]);
    for i in 0..8 {
        b.add_file(1, format!("pad_{i}.bin").as_bytes(), 0o644, b"pad");
    }

    let efs = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/resurrect",
            b.build(),
            Arc::clone(&hooked_host) as Arc<dyn FileContentHost>,
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(2),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Materialize `dirty_race.bin`, dirty its `FileContent` directly (simulating a
    // `MAP_SHARED` write + `munmap` where the dentry remains evictable), then evict dentries.
    let fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/resurrect/dirty_race.bin",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let fc = env
        .vfs
        .file_content_for_fd(&env.thread, &env.fds, fd)
        .unwrap()
        .expect("FileContent");
    env.vfs.close(&env.thread, &env.fds, fd).unwrap();
    inner_host.write_file(fc, 0, &[0xEE; 64]).unwrap();
    assert!(pool.live_frames() > 0);

    for i in 0..8 {
        let _ = env
            .vfs
            .stat(
                &env.thread,
                env.fs_ctx,
                format!("/resurrect/pad_{i}.bin").as_bytes(),
            )
            .unwrap();
    }
    let _ = efs.filesystem().evict_to_budget(&mut env.thread);
    assert!(efs.file_content_for_ino(dirty_ino).is_some());

    // Arm one-shot pause inside `file_size()` on the next cold lookup, then spawn racer.
    hooked_host
        .arm_file_size_pause
        .store(true, Ordering::Release);
    let v_racer = Arc::clone(&env.vfs);
    let q_racer = Arc::clone(&env.quiescence);
    let ctx_racer = env.fs_ctx;
    let racer = thread::spawn(move || {
        let thr = q_racer.register();
        let fds = FdTable::new(16);
        let res = v_racer.open(
            &thr,
            ctx_racer,
            &fds,
            b"/resurrect/dirty_race.bin",
            OpenFlags::RDONLY,
            0,
        );
        assert_eq!(held_lock_count(), 0);
        res
    });

    // Wait until racer is paused inside `lookup_with_thread` with `in_flight_lookups == 1`.
    entered.wait();

    // Unlink `dirty_race.bin` to completion while racer holds `in_flight_lookups == 1`.
    env.vfs
        .unlink(&env.thread, env.fs_ctx, b"/resurrect/dirty_race.bin")
        .unwrap();
    // Teardown MUST have been deferred (`pending_unlink_reclaim = true`) while racer is live.
    assert!(
        pool.live_frames() > 0,
        "dirty FileContent must stay alive until racing lookup exits"
    );
    assert!(efs.file_content_for_ino(dirty_ino).is_some());

    // Release racer: `is_hidden_in_backing` under `parent_guard` rejects resurrection with
    // `ENOENT`, and `on_lookup_complete` immediately reclaims the deferred dirty `FileContent`!
    release.wait();
    let racer_res = racer.join().unwrap();
    assert_eq!(
        racer_res.unwrap_err(),
        Errno::ENOENT,
        "racing cold lookup must observe ENOENT and never resurrect a whiteout'd entry"
    );
    assert_eq!(
        env.vfs
            .stat(&env.thread, env.fs_ctx, b"/resurrect/dirty_race.bin")
            .unwrap_err(),
        Errno::ENOENT,
        "whiteout'd base file must stay ENOENT after racing cold lookup exits"
    );
    assert_eq!(
        pool.live_frames(),
        0,
        "deferred dirty nlink==0 FileContent must be reclaimed once racing lookup completes"
    );
    assert!(efs.file_content_for_ino(dirty_ino).is_none());
    assert_eq!(env.vfs.extent_store().active_file_count(), 0);

    // Part B: Multi-threaded concurrent stress racing cold `open` against `unlink` & `rename`
    // across 32 evicted base files (half unlinked, half renamed) under live eviction.
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/resurrect_stress", 0o755)
        .unwrap();
    let stress_pool = Arc::new(ExtentPool::new());
    let stress_host = StandaloneFileContentHost::new(Arc::clone(&stress_pool));
    let mut b2 = MemoryImageBuilder::new();
    for i in 0..32usize {
        let payload = format!("base-payload-{i:02}");
        b2.add_file(
            1,
            format!("item_{i:02}.bin").as_bytes(),
            0o644,
            payload.as_bytes(),
        );
    }
    let efs2 = env
        .vfs
        .mount_extentfs(
            &env.thread,
            env.fs_ctx,
            b"/resurrect_stress",
            b2.build(),
            stress_host,
            ExtentFsConfig {
                budget: FsBudget {
                    max_dentries: Some(4),
                    max_bytes: None,
                },
                ..ExtentFsConfig::default()
            },
        )
        .unwrap();

    // Evict any cached entries so all 32 targets start cold.
    let _ = efs2.filesystem().evict_to_budget(&mut env.thread);

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..3 {
        let v = Arc::clone(&env.vfs);
        let q = Arc::clone(&env.quiescence);
        let ctx = env.fs_ctx;
        let st = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let thr = q.register();
            let fds = FdTable::new(64);
            let mut buf = [0u8; 32];
            let mut round = 0usize;
            while !st.load(Ordering::Acquire) {
                let idx = round % 32;
                round += 1;
                let path = format!("/resurrect_stress/item_{idx:02}.bin");
                match v.open(&thr, ctx, &fds, path.as_bytes(), OpenFlags::RDONLY, 0) {
                    Ok(fd) => {
                        let expected = format!("base-payload-{idx:02}");
                        let n = v.read(&thr, &fds, fd, &mut buf).unwrap();
                        assert_eq!(&buf[..n], expected.as_bytes());
                        v.close(&thr, &fds, fd).unwrap();
                    }
                    Err(Errno::ENOENT) => {}
                    Err(other) => panic!("unexpected error racing cold open: {other:?}"),
                }
            }
            assert_eq!(held_lock_count(), 0);
        }));
    }

    let fs_ev = efs2.filesystem();
    let q_ev = Arc::clone(&env.quiescence);
    let stop_ev = Arc::clone(&stop);
    let evictor = thread::spawn(move || {
        let thr = q_ev.register();
        while !stop_ev.load(Ordering::Acquire) {
            let _ = fs_ev.evict_unpinned(&thr, 16);
            thread::yield_now();
        }
        assert_eq!(held_lock_count(), 0);
    });

    // Unlink even indices and rename odd indices concurrently with cold readers & evictor.
    for i in 0..32usize {
        let src = format!("/resurrect_stress/item_{i:02}.bin");
        if i % 2 == 0 {
            env.vfs
                .unlink(&env.thread, env.fs_ctx, src.as_bytes())
                .unwrap();
        } else {
            let dst = format!("/resurrect_stress/moved_{i:02}.bin");
            env.vfs
                .rename(&env.thread, env.fs_ctx, src.as_bytes(), dst.as_bytes(), 0)
                .unwrap();
        }
    }

    stop.store(true, Ordering::Release);
    for h in readers {
        h.join().unwrap();
    }
    evictor.join().unwrap();

    // Every single original `item_*` path MUST strictly be ENOENT (zero whiteout resurrection!),
    // and every odd `moved_*` path MUST retain its exact content.
    for i in 0..32usize {
        let src = format!("/resurrect_stress/item_{i:02}.bin");
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, src.as_bytes())
                .unwrap_err(),
            Errno::ENOENT,
            "whiteout'd base path {src} was resurrected!"
        );
        if i % 2 == 1 {
            let dst = format!("/resurrect_stress/moved_{i:02}.bin");
            assert_eq!(
                env.read_to_string(dst.as_bytes()).unwrap(),
                format!("base-payload-{i:02}")
            );
            env.vfs
                .unlink(&env.thread, env.fs_ctx, dst.as_bytes())
                .unwrap();
        }
    }
    assert_eq!(stress_pool.live_frames(), 0);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn procfs_task_dir_comm_stat_status_libcuda_open_creat_trunc_and_thread_exit() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o755)
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    // Create main process (PID 1, TID 1), a worker thread in the same thread group (TID 2),
    // and a separate process (PID 3, TID 3).
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let pid1 = init.tid;
    assert_eq!(pid1, 1);
    env.tasks.set_comm(init.task, b"cuda_host");

    let worker = env
        .tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    let tid2 = worker.tid;
    assert_eq!(tid2, 2);

    let other = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .unwrap();
    let pid3 = other.tid;
    assert_eq!(pid3, 3);
    env.tasks.set_comm(other.task, b"other_proc");

    with_proc_tgid(pid1, || {
        // Initial worker comm was inherited from parent by `clone_thread`.
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "cuda_host\n"
        );

        // `stat` and `fstat` on `/proc/self/task`, `/proc/self/task/<tid>`, and `.../comm`.
        let st_task_dir = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/self/task")
            .unwrap();
        assert_eq!(st_task_dir.mode & S_IFMT, S_IFDIR);
        let st_tid_dir = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/self/task/2")
            .unwrap();
        assert_eq!(st_tid_dir.mode & S_IFMT, S_IFDIR);
        let st_comm = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/proc/self/task/2/comm")
            .unwrap();
        assert_eq!(st_comm.mode & S_IFMT, S_IFREG);

        // Exact `libcuda.so` open flags: `O_WRONLY | O_CREAT | O_TRUNC`, mode 0666.
        let fd = env
            .vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/proc/self/task/2/comm",
                OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                0o666,
            )
            .unwrap();
        let fst_comm = env.vfs.fstat(&env.thread, &env.fds, fd).unwrap();
        assert_eq!(fst_comm.mode & S_IFMT, S_IFREG);
        let written = env
            .vfs
            .write(&env.thread, &env.fds, fd, b"cuda00001400006")
            .unwrap();
        assert_eq!(written, 15);
        env.vfs.close(&env.thread, &env.fds, fd).unwrap();

        // Reading via `/proc/self/task/2/comm` and `/proc/1/task/2/comm` reflects the new name,
        // while the main thread's `comm` is untouched.
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "cuda00001400006\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/1/task/2/comm").unwrap(),
            "cuda00001400006\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/comm").unwrap(),
            "cuda_host\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/task/1/comm").unwrap(),
            "cuda_host\n"
        );
        let raw_comm = env.tasks.comm(worker.task);
        assert_eq!(&raw_comm[..15], b"cuda00001400006");
        assert_eq!(raw_comm[15], 0);

        // Truncation of >15-byte names and stripping of trailing `\n`, plus `O_RDWR`.
        let rw_fd = env
            .vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/proc/self/task/2/comm",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        env.vfs
            .write(&env.thread, &env.fds, rw_fd, b"0123456789abcdef_overflow\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "0123456789abcde\n"
        );
        env.vfs
            .write(&env.thread, &env.fds, rw_fd, b"short_name\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "short_name\n"
        );

        // `/proc/self/task/2/stat` and `/proc/self/task/2/status` report TID 2 and its comm.
        let stat_line = env.read_to_string(b"/proc/self/task/2/stat").unwrap();
        assert!(stat_line.starts_with("2 (short_name) "));
        let status = env.read_to_string(b"/proc/self/task/2/status").unwrap();
        assert!(status.contains("Name:\tshort_name\n"));
        assert!(status.contains("Tgid:\t1\n"));
        assert!(status.contains("Pid:\t2\n"));

        // `readdir` on `/proc/self/task` lists live TIDs [1, 2]; `/proc/self/task/2` lists
        // `comm`, `stat`, `status`.
        let task_entries = env.readdir_names(b"/proc/self/task").unwrap();
        assert!(task_entries.contains(&"1".to_string()));
        assert!(task_entries.contains(&"2".to_string()));
        assert!(!task_entries.contains(&"3".to_string()));

        let tid_entries = env.readdir_names(b"/proc/self/task/2").unwrap();
        assert!(tid_entries.contains(&"comm".to_string()));
        assert!(tid_entries.contains(&"stat".to_string()));
        assert!(tid_entries.contains(&"status".to_string()));

        // Nonexistent TID and TID from another process MUST return `ENOENT`, and
        // `O_CREAT` on a non-existent file under an existing TID dir returns `EACCES`.
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/999/comm",
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                    0o666,
                )
                .unwrap_err(),
            Errno::ENOENT
        );
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/2/nonexistent",
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                    0o666,
                )
                .unwrap_err(),
            Errno::EACCES
        );
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/3/comm",
                    OpenFlags::RDONLY,
                    0,
                )
                .unwrap_err(),
            Errno::ENOENT
        );
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, b"/proc/1/task/3")
                .unwrap_err(),
            Errno::ENOENT
        );

        // Same-thread-group write via explicit `/proc/1/task/2/comm` succeeds.
        env.write_all(b"/proc/1/task/2/comm", b"same_tg_ok\n")
            .unwrap();
        assert_eq!(
            env.read_to_string(b"/proc/1/task/2/comm").unwrap(),
            "same_tg_ok\n"
        );
        assert_eq!(
            env.read_to_string(b"/proc/self/task/2/comm").unwrap(),
            "same_tg_ok\n"
        );

        // Cross-process `comm` writes MUST fail with `EINVAL` (Linux `comm_write`
        // `same_thread_group` check) and leave the target process's `comm` unchanged.
        assert_eq!(
            env.write_all(b"/proc/3/comm", b"hijacked\n").unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(
            env.write_all(b"/proc/3/task/3/comm", b"hijacked\n")
                .unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(env.read_to_string(b"/proc/3/comm").unwrap(), "other_proc\n");
        assert_eq!(
            env.read_to_string(b"/proc/3/task/3/comm").unwrap(),
            "other_proc\n"
        );

        // Switching to process 3: it can write its own `comm`, but cannot write
        // process 1's `/proc/1/comm` or `/proc/1/task/2/comm`.
        with_proc_tgid(pid3, || {
            env.write_all(b"/proc/3/task/3/comm", b"other_self\n")
                .unwrap();
            assert_eq!(
                env.read_to_string(b"/proc/3/task/3/comm").unwrap(),
                "other_self\n"
            );
            assert_eq!(env.read_to_string(b"/proc/3/comm").unwrap(), "other_self\n");
            assert_eq!(
                env.write_all(b"/proc/1/comm", b"hijack1\n").unwrap_err(),
                Errno::EINVAL
            );
            assert_eq!(
                env.write_all(b"/proc/1/task/2/comm", b"hijack2\n")
                    .unwrap_err(),
                Errno::EINVAL
            );
            assert_eq!(env.read_to_string(b"/proc/1/comm").unwrap(), "cuda_host\n");
            assert_eq!(
                env.read_to_string(b"/proc/1/task/2/comm").unwrap(),
                "same_tg_ok\n"
            );
        });

        // Exit worker thread TID 2: it disappears from `/proc/self/task`, lookups return
        // `ENOENT`, and the already-open FD returns `ESRCH`.
        assert!(!env.tasks.exit_task(worker.owner, 0, &env.thread));
        let task_entries_after = env.readdir_names(b"/proc/self/task").unwrap();
        assert!(task_entries_after.contains(&"1".to_string()));
        assert!(!task_entries_after.contains(&"2".to_string()));
        assert_eq!(
            env.vfs
                .stat(&env.thread, env.fs_ctx, b"/proc/self/task/2")
                .unwrap_err(),
            Errno::ENOENT
        );
        assert_eq!(
            env.vfs
                .open(
                    &env.thread,
                    env.fs_ctx,
                    &env.fds,
                    b"/proc/self/task/2/comm",
                    OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::TRUNC,
                    0o666,
                )
                .unwrap_err(),
            Errno::ENOENT
        );
        let mut buf = [0u8; 32];
        assert_eq!(
            env.vfs
                .read(&env.thread, &env.fds, rw_fd, &mut buf)
                .unwrap_err(),
            Errno::ESRCH
        );
        assert_eq!(
            env.vfs
                .write(&env.thread, &env.fds, rw_fd, b"dead")
                .unwrap_err(),
            Errno::ESRCH
        );
        env.vfs.close(&env.thread, &env.fds, rw_fd).unwrap();
    });

    assert_eq!(procfs.dynamic_attr_node_count(), 0);
    assert!(env.tasks.exit_task(other.owner, 0, &env.thread));
    assert!(env.tasks.exit_task(init.owner, 0, &env.thread));
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn proc_uptime_and_stat_reflect_clock_rebase() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o755)
        .unwrap();
    let _proc = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    let parse_uptime = |s: &str| -> f64 { s.split_whitespace().next().unwrap().parse().unwrap() };
    let parse_btime = |s: &str| -> u64 {
        s.lines()
            .find_map(|l| l.strip_prefix("btime "))
            .expect("btime line")
            .trim()
            .parse()
            .unwrap()
    };

    let up_before = parse_uptime(&env.read_to_string(b"/proc/uptime").unwrap());
    let btime_before = parse_btime(&env.read_to_string(b"/proc/stat").unwrap());

    // Shift boottime by +500s and realtime by +1000s (so realtime - boottime shifts by +500s).
    env.tasks
        .clock_rebase()
        .set_offsets(rvisor_kernel_task::ClockOffsets {
            monotonic_offset_ns: 100_000_000_000,
            boottime_offset_ns: 500_000_000_000,
            realtime_offset_ns: 1_000_000_000_000,
        });

    let up_after = parse_uptime(&env.read_to_string(b"/proc/uptime").unwrap());
    let btime_after = parse_btime(&env.read_to_string(b"/proc/stat").unwrap());

    assert!(
        up_after >= up_before + 499.0 && up_after <= up_before + 505.0,
        "/proc/uptime must reflect rebased CLOCK_BOOTTIME: {up_before} -> {up_after}"
    );
    assert!(
        btime_after >= btime_before + 498 && btime_after <= btime_before + 502,
        "/proc/stat btime must reflect rebased CLOCK_REALTIME - CLOCK_BOOTTIME: {btime_before} -> {btime_after}"
    );

    // Shifting boottime and realtime by the exact same delta keeps btime invariant.
    env.tasks
        .clock_rebase()
        .set_offsets(rvisor_kernel_task::ClockOffsets {
            monotonic_offset_ns: 300_000_000_000,
            boottime_offset_ns: 700_000_000_000,
            realtime_offset_ns: 1_200_000_000_000,
        });
    let btime_same = parse_btime(&env.read_to_string(b"/proc/stat").unwrap());
    assert!(
        btime_same.abs_diff(btime_after) <= 1,
        "btime must stay invariant when realtime and boottime shift equally: {btime_after} -> {btime_same}"
    );
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn proc_task_stat_and_status_reflect_running_sleeping_stopped_and_zombie() {
    use rvisor_kernel_abi::signal::{SIGCONT, SIGSTOP, SigInfo};
    use rvisor_kernel_task::WaitKind;

    let mut env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o755)
        .unwrap();
    let _proc = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    let parse_stat_state = |s: &str| -> char {
        let after_comm = s.rsplit_once(") ").expect("stat comm").1;
        after_comm.chars().next().expect("state char")
    };
    let parse_status_state = |s: &str| -> String {
        s.lines()
            .find_map(|l| l.strip_prefix("State:\t"))
            .expect("State line")
            .to_string()
    };

    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .unwrap();
    let sibling = env
        .tasks
        .clone_thread_with_options(&init.owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    let child = env
        .tasks
        .fork_process(&init.owner, ForkOptions::default(), &env.thread)
        .unwrap();

    let init_stat = format!("/proc/{}/stat", init.tid);
    let init_status = format!("/proc/{}/status", init.tid);
    let sib_stat = format!("/proc/{}/task/{}/stat", init.tid, sibling.tid);
    let sib_status = format!("/proc/{}/task/{}/status", init.tid, sibling.tid);
    let child_stat = format!("/proc/{}/stat", child.tid);
    let child_status = format!("/proc/{}/status", child.tid);

    // 1. Running ('R') for both leader and sibling.
    assert_eq!(
        parse_stat_state(&env.read_to_string(init_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(init_status.as_bytes()).unwrap()),
        "R (running)"
    );
    assert_eq!(
        parse_stat_state(&env.read_to_string(sib_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(sib_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // 2. Sibling enters interruptible wait -> sibling shows 'S' while leader remains 'R'.
    let tasks_for_sib = Arc::clone(&env.tasks);
    let quiescence_for_sib = Arc::clone(&env.quiescence);
    let sib_handle = sibling.task;
    let sib_owner = sibling.owner;
    let sib_join = thread::spawn(move || {
        let mut t = quiescence_for_sib.register();
        let ticket = tasks_for_sib.prepare_wait(sib_handle);
        let _ = tasks_for_sib.wait_with_ticket(
            &sib_owner,
            &mut t,
            ticket,
            WaitKind::Interruptible,
            None,
        );
        (sib_owner, t)
    });

    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !env.tasks.waiters().is_in_interruptible_wait(sib_handle) {
        assert!(
            Instant::now() < wait_deadline,
            "sibling did not enter interruptible wait"
        );
        thread::yield_now();
    }

    assert_eq!(
        parse_stat_state(&env.read_to_string(sib_stat.as_bytes()).unwrap()),
        'S'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(sib_status.as_bytes()).unwrap()),
        "S (sleeping)"
    );
    assert_eq!(
        parse_stat_state(&env.read_to_string(init_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(init_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // Wake sibling -> transitions back to 'R'.
    assert!(env.tasks.waiters().wake_event(sib_handle));
    let (sib_owner, _sib_thread) = sib_join.join().unwrap();
    assert_eq!(
        parse_stat_state(&env.read_to_string(sib_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(sib_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // 3. Job-control stop ('T') takes precedence over 'R'/'S', and SIGCONT restores 'R'.
    env.tasks
        .notify_group_stopped(child.thread_group, SIGSTOP, &env.thread);
    assert_eq!(
        parse_stat_state(&env.read_to_string(child_stat.as_bytes()).unwrap()),
        'T'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(child_status.as_bytes()).unwrap()),
        "T (stopped)"
    );

    env.tasks
        .queue_group_signal(child.thread_group, SIGCONT, SigInfo::default(), &env.thread)
        .unwrap();
    assert_eq!(
        parse_stat_state(&env.read_to_string(child_stat.as_bytes()).unwrap()),
        'R'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(child_status.as_bytes()).unwrap()),
        "R (running)"
    );

    // 4. Exited unreaped child shows 'Z' (zombie).
    assert!(env.tasks.exit_task(child.owner, 0, &env.thread));
    assert_eq!(
        parse_stat_state(&env.read_to_string(child_stat.as_bytes()).unwrap()),
        'Z'
    );
    assert_eq!(
        parse_status_state(&env.read_to_string(child_status.as_bytes()).unwrap()),
        "Z (zombie)"
    );

    let mut deferred = DeferredList::new();
    let reaped = env
        .tasks
        .wait_for_child(
            &init.owner,
            child.tid as i32,
            WNOHANG,
            &mut env.thread,
            &mut deferred,
        )
        .unwrap();
    assert!(reaped.is_some());
    assert!(!env.tasks.exit_task(sib_owner, 0, &env.thread));
    assert!(env.tasks.exit_task(init.owner, 0, &env.thread));
    assert_eq!(held_lock_count(), 0);
}

// Keep `S_IFLNK` / `S_IFREG` verified in scope.
#[allow(dead_code)]
const _SANITY_MODES: (u32, u32) = (S_IFREG, S_IFLNK);

#[test]
fn proc_maps_deduplicates_deleted_fallback_lookups_per_origin() {
    use core::sync::atomic::AtomicUsize;
    use rvisor_kernel_core::kind::{AddressSpace, Dentry, Mount};
    use rvisor_kernel_fs::{
        BackingEntry, FileKind, Filesystem, FilesystemConfig, FsBacking, ProcMemory,
    };
    use rvisor_kernel_mm::{MappingFlags, MappingKind, NamedVmaInfo, VmaInfo, VmaOrigin};

    struct CountingBacking {
        lookups: Arc<AtomicUsize>,
    }

    impl FsBacking for CountingBacking {
        fn supports_lookup_miss(&self) -> bool {
            true
        }

        fn lookup(&self, _parent_ino: u64, name: &[u8]) -> Result<Option<BackingEntry>, Errno> {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            if name == b"app.elf" {
                Ok(Some(BackingEntry {
                    ino: 42,
                    mode: S_IFREG | 0o755,
                    uid: 0,
                    gid: 0,
                    nlink: 1,
                    rdev: 0,
                    size: 4096,
                    file_kind: FileKind::REGULAR,
                    backend_id: 0,
                    symlink_target: None,
                }))
            } else {
                Ok(None)
            }
        }
    }

    struct FixedProcMem {
        vmas: Vec<NamedVmaInfo>,
    }

    impl ProcMemory for FixedProcMem {
        fn vmas(&self, _space: Handle<AddressSpace>) -> Vec<VmaInfo> {
            self.vmas.iter().map(|n| n.vma).collect()
        }

        fn named_vmas(&self, _space: Handle<AddressSpace>) -> Vec<NamedVmaInfo> {
            self.vmas.clone()
        }
    }

    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/vol", 0o755)
        .unwrap();

    let lookups = Arc::new(AtomicUsize::new(0));
    let vol_fs = Filesystem::new(
        Arc::clone(&env.quiescence),
        &env.thread,
        FilesystemConfig::compact("vol"),
        Some(Arc::new(CountingBacking {
            lookups: Arc::clone(&lookups),
        })),
    )
    .unwrap();
    let vol_dev = vol_fs.id().raw();
    let vol_mount: Handle<Mount> = env
        .vfs
        .mount_at(&env.thread, env.fs_ctx, b"/vol", vol_fs, MountFlags::EMPTY)
        .unwrap();

    let _procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();

    let space = Handle::<AddressSpace>::from_raw_parts(1, 1);
    let spawned = env
        .tasks
        .spawn_init_process(
            &env.thread,
            TaskHandleSet {
                address_space: space,
                ..TaskHandleSet::default()
            },
        )
        .unwrap();

    // Stale/evicted dentry handle so `dentry_pin_word` returns None and triggers fallback walk.
    let evicted_dentry = Handle::<Dentry>::from_raw_parts(999, 1);
    let app_origin = Arc::new(VmaOrigin::new(
        "/vol/app.elf",
        vol_dev,
        42,
        vol_mount,
        evicted_dentry,
        false,
    ));
    let missing_origin = Arc::new(VmaOrigin::new(
        "/vol/missing.so",
        vol_dev,
        99,
        vol_mount,
        evicted_dentry,
        false,
    ));

    let mut named_vmas = Vec::new();
    for i in 0..4u64 {
        named_vmas.push(NamedVmaInfo {
            vma: VmaInfo {
                start: 0x0040_0000 + i * 0x1000,
                end: 0x0040_1000 + i * 0x1000,
                prot: Prot::READ,
                kind: MappingKind::File,
                flags: MappingFlags::PRIVATE,
                file_content: Handle::INVALID,
                file_offset: i * 0x1000,
            },
            origin: Some(Arc::clone(&app_origin)),
        });
    }
    for i in 0..3u64 {
        named_vmas.push(NamedVmaInfo {
            vma: VmaInfo {
                start: 0x0050_0000 + i * 0x1000,
                end: 0x0050_1000 + i * 0x1000,
                prot: Prot::READ,
                kind: MappingKind::File,
                flags: MappingFlags::PRIVATE,
                file_content: Handle::INVALID,
                file_offset: i * 0x1000,
            },
            origin: Some(Arc::clone(&missing_origin)),
        });
    }
    env.vfs
        .set_proc_memory(Arc::new(FixedProcMem { vmas: named_vmas }));

    let maps = env.read_to_string(b"/proc/1/maps").unwrap();

    // 4 VMAs of /vol/app.elf + 3 VMAs of /vol/missing.so => 2 distinct origins => 2 lookups!
    assert_eq!(
        lookups.load(Ordering::Relaxed),
        2,
        "expected exactly 1 fallback lookup per distinct origin; maps:\n{maps}"
    );
    assert_eq!(maps.matches("/vol/app.elf\n").count(), 4, "{maps}");
    assert_eq!(
        maps.matches("/vol/missing.so (deleted)\n").count(),
        3,
        "{maps}"
    );
    let _ = env.tasks.exit_task(spawned.owner, 0, &env.thread);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn proc_pid_fd_socket_symlinks_use_file_handle_inode() {
    let env = TestEnv::new();
    env.vfs
        .mkdir(&env.thread, env.fs_ctx, b"/proc", 0o555)
        .unwrap();
    let procfs = env
        .vfs
        .mount_procfs(&env.thread, env.fs_ctx, b"/proc", ProcFsConfig::default())
        .unwrap();
    let registry = procfs.process_registry().expect("default registry");
    let init = env
        .tasks
        .spawn_init_process(&env.thread, TaskHandleSet::default())
        .expect("init");
    assert_eq!(init.tgid, 1);

    let child_fds = FdTable::with_default_limit();
    registry.set_fd_table(1, Arc::clone(&child_fds));

    // Use distinct backend_ids far away from the FileDescription handles so a
    // regression back to `meta.backend_id` fails immediately.
    let cases = [
        (rvisor_kernel_fs::FileKind::UNIX_SOCKET, 0x10_0001u64),
        (rvisor_kernel_fs::FileKind::INET_SOCKET, 0x20_0002u64),
        (rvisor_kernel_fs::FileKind::NETLINK_SOCKET, 0x30_0003u64),
    ];

    let mut opened = Vec::new();
    for (kind, backend_id) in cases {
        let fd = env
            .vfs
            .create_anon_fd(
                &env.thread,
                &child_fds,
                kind,
                OpenFlags::RDWR,
                backend_id,
                0,
            )
            .unwrap();
        let file_h = child_fds
            .list_open_fds()
            .into_iter()
            .find_map(|(n, h)| (n == fd).then_some(h))
            .expect("socket fd installed");
        let expected_ino = file_h.to_u64().max(1);
        assert_ne!(
            expected_ino, backend_id,
            "test invariant: handle inode must differ from backend_id"
        );
        let expected = format!("socket:[{expected_ino}]");
        let link = String::from_utf8(
            env.vfs
                .readlink(
                    &env.thread,
                    env.fs_ctx,
                    format!("/proc/1/fd/{fd}").as_bytes(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(link, expected, "kind={kind:?}");

        // Duplicated FDs share the same FileDescription handle and socket inode.
        let dup_fd = env.vfs.dup(&env.thread, &child_fds, fd).unwrap();
        let dup_link = String::from_utf8(
            env.vfs
                .readlink(
                    &env.thread,
                    env.fs_ctx,
                    format!("/proc/1/fd/{dup_fd}").as_bytes(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dup_link, expected, "dup kind={kind:?}");
        opened.push(dup_fd);
        opened.push(fd);
    }

    for fd in opened {
        env.vfs.close(&env.thread, &child_fds, fd).unwrap();
    }
    let _ = env.tasks.exit_task(init.owner, 0, &env.thread);
    assert_eq!(held_lock_count(), 0);
}
