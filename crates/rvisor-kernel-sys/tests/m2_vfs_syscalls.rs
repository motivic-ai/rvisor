#![forbid(unsafe_code)]

//! M2 file and VFS syscalls on both `Arm64` and `X86_64` dispatch tables: pipes, `dup*`,
//! positional/vector I/O, the `stat` family with byte-exact Linux layouts, `getdents64`,
//! cwd, namespace mutations, metadata, `eventfd`, `utimensat`, `statfs`, `sendfile`,
//! file-backed `mmap`, and `madvise`. Every test drives handlers through the generated
//! dispatch tables over a real `Vfs` + `MmManager`.

mod common;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    DevFs, DevPtsFs, ExtentFs, ExtentFsConfig, FdTable, FileContentHost, MemFs, MemoryImageBuilder,
    MountFlags, TmpFs, TmpFsConfig, Vfs,
};
use rvisor_kernel_mm::{FaultError, MmConfig, MmManager};
use rvisor_kernel_sys::{
    SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64, dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;
const SCRATCH_LEN: u64 = 64 * PAGE;
/// Unmapped guest address: every copy-in/out through it faults.
const BAD: u64 = 0x10;

const AT_FDCWD: u64 = -100i64 as u64;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_SYMLINK_FOLLOW: u64 = 0x400;
const AT_EMPTY_PATH: u64 = 0x1000;
const O_RDONLY: u64 = 0;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_EXCL: u64 = 0o200;
const O_APPEND: u64 = 0o2000;
const O_NONBLOCK: u64 = 0o4000;
const O_CLOEXEC: u64 = 0o2000000;
const F_GETFD: u64 = 1;
const SEEK_SET: u64 = 0;
const SEEK_CUR: u64 = 1;
const SEEK_END: u64 = 2;
const PROT_READ: u64 = 1;
const PROT_WRITE: u64 = 2;
const MAP_SHARED: u64 = 1;
const MAP_PRIVATE: u64 = 2;
const MAP_ANONYMOUS: u64 = 0x20;
const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;
const S_IFIFO: u32 = 0o010000;
const UTIME_OMIT: i64 = (1 << 30) - 2;

// ============================================================================
// Minimal dual-arch Platform: bookkeeping only (guest memory lives in ExtentPool).
// ============================================================================

struct TestPlatform {
    arch: ArchKind,
    next_space: AtomicU64,
}

impl TestPlatform {
    fn new(arch: ArchKind) -> Arc<Self> {
        Arc::new(Self {
            arch,
            next_space: AtomicU64::new(1),
        })
    }
}

impl Platform for TestPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: self.arch,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: match self.arch {
                ArchKind::Arm64 => rvisor_kernel_arch::arm64::DEFAULT_FP_LAYOUT,
                ArchKind::X86_64 => rvisor_kernel_arch::x86_64::DEFAULT_FP_LAYOUT,
            },
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        match self.arch {
            ArchKind::Arm64 => ARM64_LAYOUT,
            ArchKind::X86_64 => X86_64_LAYOUT,
        }
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        Ok(SpaceId(self.next_space.fetch_add(1, Ordering::Relaxed)))
    }

    fn destroy_address_space(&self, _space: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }

    fn new_vcpu(&self, _cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn map(
        &self,
        _space: SpaceId,
        _at: GuestRange,
        _src: MapSource,
        _prot: Prot,
    ) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _space: SpaceId, _at: GuestRange, _prot: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _space: SpaceId, _at: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(
        &self,
        _vcpu: VcpuId,
        _space: SpaceId,
        _regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn get_fp_state(&self, _vcpu: VcpuId, _out: &mut [u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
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

// ============================================================================
// Test environment: MemFs root, /tmp TmpFs, /dev DevFs, /img ExtentFs over MmManager.
// ============================================================================

struct Env {
    arch: ArchKind,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    tmp: TmpFs,
    _dev: (DevFs, DevPtsFs),
    _img: ExtentFs,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    thread: RegisteredThread,
    as_handle: Handle<AddressSpace>,
    thread_group: Handle<ThreadGroup>,
    _task: Handle<Task>,
    owner: Option<PrivateOwner<Task>>,
    deferred: DeferredList,
    scratch: u64,
    bump: Cell<u64>,
    _quiescence: Arc<QuiescenceDomain>,
}

/// Three-page base image file under `/img/base.bin` (`0x11`, `0x22`, `0x33` pages).
fn image_bytes() -> Vec<u8> {
    let mut data = vec![0u8; 3 * PAGE as usize];
    data[..PAGE as usize].fill(0x11);
    data[PAGE as usize..2 * PAGE as usize].fill(0x22);
    data[2 * PAGE as usize..].fill(0x33);
    data
}

impl Env {
    fn new(arch: ArchKind) -> Self {
        common::ensure_test_host();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("TaskTables"));
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::new(ExtentPool::new()),
                TestPlatform::new(arch),
                MmConfig::default(),
            )
            .expect("MmManager"),
        );
        let vfs = Vfs::with_content_host(
            Arc::clone(&tasks),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
        )
        .expect("Vfs");
        let thread = quiescence.register();
        let root = MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        for dir in [&b"/tmp"[..], b"/dev", b"/img"] {
            vfs.mkdir(&thread, fs_ctx, dir, 0o755).unwrap();
        }
        let tmp = vfs
            .mount_tmpfs(&thread, fs_ctx, b"/tmp", TmpFsConfig::default())
            .unwrap();
        let dev = vfs.mount_devfs(&thread, fs_ctx, b"/dev").unwrap();
        let mut b = MemoryImageBuilder::new();
        b.add_file(1, b"base.bin", 0o644, &image_bytes());
        let img = vfs
            .mount_extentfs(
                &thread,
                fs_ctx,
                b"/img",
                b.build(),
                Arc::clone(&mm) as Arc<dyn FileContentHost>,
                ExtentFsConfig::default(),
            )
            .unwrap();

        let as_handle = mm.create_address_space(&thread).unwrap();
        let scratch = mm
            .mmap_anonymous_abi(
                &thread,
                as_handle,
                0,
                SCRATCH_LEN,
                (PROT_READ | PROT_WRITE) as u32,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u32,
            )
            .unwrap();
        let SpawnedTask {
            task,
            thread_group,
            owner,
            ..
        } = tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        Self {
            arch,
            tasks,
            mm,
            vfs,
            _root: root,
            tmp,
            _dev: dev,
            _img: img,
            fs_ctx,
            fds: FdTable::with_default_limit(),
            thread,
            as_handle,
            thread_group,
            _task: task,
            owner: Some(owner),
            deferred: DeferredList::new(),
            scratch,
            bump: Cell::new(scratch),
            _quiescence: quiescence,
        }
    }

    fn nr(&self, name: &str) -> usize {
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} not registered"));
        match self.arch {
            ArchKind::Arm64 => spec.nr_arm64,
            ArchKind::X86_64 => spec.nr_x86_64,
        }
        .unwrap_or_else(|| panic!("{name} not registered on {:?}", self.arch))
    }

    fn call(&mut self, name: &str, a: &[u64]) -> SyscallOutcome {
        let nr = self.nr(name);
        let mut args = [0u64; 6];
        args[..a.len()].copy_from_slice(a);
        let mut ctx = SyscallCtx {
            mm: &*self.mm,
            tasks: &self.tasks,
            owner: self.owner.as_mut().expect("owner"),
            thread_group: self.thread_group,
            address_space: self.as_handle,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr as u64,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: Some(&self.vfs),
            fd_table: Some(&self.fds),
            fs_ctx: Some(self.fs_ctx),
            net: None,
            kernel: None,
        };
        let args = SyscallArgs { args };
        match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &args),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &args),
        }
    }

    #[track_caller]
    fn ok(&mut self, name: &str, a: &[u64]) -> u64 {
        match self.call(name, a) {
            SyscallOutcome::Return(v) => v,
            other => panic!(
                "{:?} {name}{a:x?}: expected success, got {other:?}",
                self.arch
            ),
        }
    }

    #[track_caller]
    fn err(&mut self, name: &str, a: &[u64]) -> Errno {
        match self.call(name, a) {
            SyscallOutcome::Error(e) => e,
            other => panic!(
                "{:?} {name}{a:x?}: expected error, got {other:?}",
                self.arch
            ),
        }
    }

    fn alloc(&self, len: u64) -> u64 {
        let at = self.bump.get();
        let next = (at + len).next_multiple_of(16);
        assert!(next <= self.scratch + SCRATCH_LEN, "scratch exhausted");
        self.bump.set(next);
        at
    }

    fn put(&self, data: &[u8]) -> u64 {
        let at = self.alloc(data.len() as u64);
        self.write(at, data);
        at
    }

    fn cstr(&self, s: &str) -> u64 {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        self.put(&b)
    }

    fn write(&self, addr: u64, data: &[u8]) {
        self.mm.copy_out(self.as_handle, addr, data).unwrap();
    }

    fn read(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        self.mm.copy_in(self.as_handle, addr, &mut out).unwrap();
        out
    }

    fn u32_at(&self, addr: u64) -> u32 {
        u32::from_le_bytes(self.read(addr, 4).try_into().unwrap())
    }

    fn u64_at(&self, addr: u64) -> u64 {
        u64::from_le_bytes(self.read(addr, 8).try_into().unwrap())
    }

    fn open(&mut self, path: &str, flags: u64, mode: u64) -> u64 {
        let p = self.cstr(path);
        self.ok("openat", &[AT_FDCWD, p, flags, mode])
    }

    fn write_fd(&mut self, fd: u64, data: &[u8]) -> u64 {
        let buf = self.put(data);
        self.ok("write", &[fd, buf, data.len() as u64])
    }

    fn read_fd(&mut self, fd: u64, len: usize) -> Vec<u8> {
        let buf = self.alloc(len as u64);
        let n = self.ok("read", &[fd, buf, len as u64]) as usize;
        self.read(buf, n)
    }

    fn create(&mut self, path: &str, data: &[u8]) {
        let fd = self.open(path, O_CREAT | O_RDWR, 0o644);
        if !data.is_empty() {
            self.write_fd(fd, data);
        }
        self.ok("close", &[fd]);
    }

    fn o_directory(&self) -> u64 {
        u64::from(match self.arch {
            ArchKind::Arm64 => rvisor_kernel_abi::arm64::O_DIRECTORY,
            ArchKind::X86_64 => rvisor_kernel_abi::x86_64::O_DIRECTORY,
        })
    }

    /// `(st_mode, st_size, st_nlink, st_ino)` decoded from the guest `struct stat` layout.
    fn stat_fields(&self, buf: u64) -> (u32, u64, u64, u64) {
        match self.arch {
            ArchKind::Arm64 => (
                self.u32_at(buf + 16),
                self.u64_at(buf + 48),
                u64::from(self.u32_at(buf + 20)),
                self.u64_at(buf + 8),
            ),
            ArchKind::X86_64 => (
                self.u32_at(buf + 24),
                self.u64_at(buf + 48),
                self.u64_at(buf + 16),
                self.u64_at(buf + 8),
            ),
        }
    }

    fn stat_path(&mut self, path: &str, flags: u64) -> (u32, u64, u64, u64) {
        let p = self.cstr(path);
        let buf = self.alloc(160);
        self.ok("newfstatat", &[AT_FDCWD, p, buf, flags]);
        self.stat_fields(buf)
    }

    fn stat_size(&self) -> usize {
        match self.arch {
            ArchKind::Arm64 => 128,
            ArchKind::X86_64 => 144,
        }
    }

    fn teardown(mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        self.vfs.unpin_fs_context(&self.thread, self.fs_ctx);
        if let Some(owner) = self.owner.take() {
            self.tasks.exit_task(owner, 0, &self.thread);
        }
        let _ = self
            .tasks
            .reap_thread_group(self.thread_group, &self.thread, &mut self.deferred);
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
        let _ = self.mm.destroy_address_space(&self.thread, self.as_handle);
    }
}

fn each_arch(f: impl Fn(&mut Env)) {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        f(&mut env);
        env.teardown();
    }
}

// ============================================================================
// Registration
// ============================================================================

#[test]
fn every_vfs_syscall_is_registered_at_its_linux_number() {
    let both: &[(&str, usize, usize)] = &[
        ("getcwd", 17, 79),
        ("eventfd2", 19, 290),
        ("dup", 23, 32),
        ("dup3", 24, 292),
        ("mknodat", 33, 259),
        ("mkdirat", 34, 258),
        ("unlinkat", 35, 263),
        ("symlinkat", 36, 266),
        ("linkat", 37, 265),
        ("renameat", 38, 264),
        ("statfs", 43, 137),
        ("fstatfs", 44, 138),
        ("truncate", 45, 76),
        ("ftruncate", 46, 77),
        ("faccessat", 48, 269),
        ("chdir", 49, 80),
        ("fchdir", 50, 81),
        ("fchmod", 52, 91),
        ("fchmodat", 53, 268),
        ("fchownat", 54, 260),
        ("fchown", 55, 93),
        ("pipe2", 59, 293),
        ("getdents64", 61, 217),
        ("lseek", 62, 8),
        ("readv", 65, 19),
        ("pread64", 67, 17),
        ("pwrite64", 68, 18),
        ("preadv", 69, 295),
        ("pwritev", 70, 296),
        ("sendfile", 71, 40),
        ("pselect6", 72, 270),
        ("readlinkat", 78, 267),
        ("newfstatat", 79, 262),
        ("fstat", 80, 5),
        ("fsync", 82, 74),
        ("fdatasync", 83, 75),
        ("utimensat", 88, 280),
        ("umask", 166, 95),
        ("mmap", 222, 9),
        ("madvise", 233, 28),
        ("renameat2", 276, 316),
        ("statx", 291, 332),
        ("faccessat2", 439, 439),
    ];
    let x86_only: &[(&str, usize)] = &[
        ("stat", 4),
        ("lstat", 6),
        ("access", 21),
        ("pipe", 22),
        ("select", 23),
        ("dup2", 33),
        ("rename", 82),
        ("mkdir", 83),
        ("rmdir", 84),
        ("creat", 85),
        ("link", 86),
        ("unlink", 87),
        ("symlink", 88),
        ("readlink", 89),
        ("chmod", 90),
        ("chown", 92),
        ("lchown", 94),
        ("mknod", 133),
        ("eventfd", 284),
    ];
    let spec = |name: &str| {
        *sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} missing"))
    };
    for &(name, a, x) in both {
        let s = spec(name);
        assert_eq!((s.nr_arm64, s.nr_x86_64), (Some(a), Some(x)), "{name}");
    }
    for &(name, x) in x86_only {
        let s = spec(name);
        assert_eq!((s.nr_arm64, s.nr_x86_64), (None, Some(x)), "{name}");
    }
    assert!(sys::REGISTERED_SYSCALLS.iter().all(|s| s.name != "_fs"));
}

// ============================================================================
// stat family: byte-exact layouts
// ============================================================================

#[test]
fn fstat_writes_exact_linux_struct_stat_per_arch() {
    each_arch(|env| {
        let fd = env.open("/tmp/f", O_CREAT | O_RDWR, 0o640);
        env.write_fd(fd, b"hello");
        let st = env.vfs.fstat(&env.thread, &env.fds, fd as u32).unwrap();

        let size = env.stat_size();
        let buf = env.alloc(size as u64 + 16);
        env.write(buf, &vec![0xAA; size + 16]);
        assert_eq!(env.ok("fstat", &[fd, buf]), 0);
        let raw = env.read(buf, size + 16);
        assert!(
            raw[size..].iter().all(|&b| b == 0xAA),
            "wrote past struct stat"
        );

        let le64 = |o: usize| u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
        let le32 = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
        assert_eq!(le64(0), st.dev);
        assert_eq!(le64(8), st.ino);
        match env.arch {
            ArchKind::Arm64 => {
                assert_eq!(le32(16), S_IFREG | 0o640);
                assert_eq!(le32(20), 1);
                assert_eq!(le32(24), 0);
                assert_eq!(le32(28), 0);
                assert_eq!(le64(48), 5);
                assert_eq!(le32(56), 4096);
                assert_eq!(le32(60), 0);
                assert_eq!(le64(64), 1);
            }
            ArchKind::X86_64 => {
                assert_eq!(le64(16), 1);
                assert_eq!(le32(24), S_IFREG | 0o640);
                assert_eq!(le32(28), 0);
                assert_eq!(le32(32), 0);
                assert_eq!(le32(36), 0);
                assert_eq!(le64(48), 5);
                assert_eq!(le64(56), 4096);
                assert_eq!(le64(64), 1);
            }
        }
        assert_eq!(le64(88), st.mtime_ns / 1_000_000_000);
        assert_eq!(le64(96), st.mtime_ns % 1_000_000_000);

        assert_eq!(env.err("fstat", &[fd, BAD]), Errno::EFAULT);
        assert_eq!(env.err("fstat", &[999, buf]), Errno::EBADF);
    });
}

#[test]
fn newfstatat_stat_lstat_follow_flags_and_errnos() {
    each_arch(|env| {
        env.create("/tmp/target", b"abc");
        let t = env.cstr("target");
        let l = env.cstr("/tmp/link");
        env.ok("symlinkat", &[t, AT_FDCWD, l]);

        let (mode, size, _, _) = env.stat_path("/tmp/link", 0);
        assert_eq!((mode & S_IFMT, size), (S_IFREG, 3));
        let (mode, size, _, _) = env.stat_path("/tmp/link", AT_SYMLINK_NOFOLLOW);
        assert_eq!((mode & S_IFMT, size), (S_IFLNK, 6));
        let (mode, ..) = env.stat_path("/tmp", 0);
        assert_eq!(mode & S_IFMT, S_IFDIR);

        // dirfd-relative and AT_EMPTY_PATH on an fd.
        let dirfd = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        let rel = env.cstr("target");
        let buf = env.alloc(160);
        env.ok("newfstatat", &[dirfd, rel, buf, 0]);
        assert_eq!(env.stat_fields(buf).1, 3);
        let fd = env.open("/tmp/target", O_RDONLY, 0);
        let empty = env.cstr("");
        env.ok("newfstatat", &[fd, empty, buf, AT_EMPTY_PATH]);
        assert_eq!(env.stat_fields(buf).1, 3);
        assert_eq!(env.err("newfstatat", &[fd, empty, buf, 0]), Errno::ENOENT);

        let missing = env.cstr("/tmp/missing");
        assert_eq!(
            env.err("newfstatat", &[AT_FDCWD, missing, buf, 0]),
            Errno::ENOENT
        );
        let notdir = env.cstr("/tmp/target/x");
        assert_eq!(
            env.err("newfstatat", &[AT_FDCWD, notdir, buf, 0]),
            Errno::ENOTDIR
        );
        assert_eq!(env.err("newfstatat", &[fd, rel, buf, 0]), Errno::ENOTDIR);
        assert_eq!(env.err("newfstatat", &[77, rel, buf, 0]), Errno::EBADF);
        assert_eq!(
            env.err("newfstatat", &[AT_FDCWD, BAD, buf, 0]),
            Errno::EFAULT
        );
        let p = env.cstr("/tmp/target");
        assert_eq!(env.err("newfstatat", &[AT_FDCWD, p, BAD, 0]), Errno::EFAULT);
        assert_eq!(
            env.err("newfstatat", &[AT_FDCWD, p, buf, 0x1]),
            Errno::EINVAL
        );

        if env.arch == ArchKind::X86_64 {
            let l = env.cstr("/tmp/link");
            env.ok("stat", &[l, buf]);
            assert_eq!(env.stat_fields(buf).0 & S_IFMT, S_IFREG);
            env.ok("lstat", &[l, buf]);
            assert_eq!(env.stat_fields(buf).0 & S_IFMT, S_IFLNK);
            assert_eq!(env.err("stat", &[missing, buf]), Errno::ENOENT);
        }
    });
}

#[test]
fn statx_writes_exact_256_byte_struct() {
    each_arch(|env| {
        env.create("/tmp/sx", b"0123456789");
        let p = env.cstr("/tmp/sx");
        let buf = env.alloc(256 + 16);
        env.write(buf, &[0xAA; 272]);
        env.ok("statx", &[AT_FDCWD, p, 0, 0x7ff, buf]);
        let raw = env.read(buf, 272);
        assert!(raw[256..].iter().all(|&b| b == 0xAA));
        let le32 = |o: usize| u32::from_le_bytes(raw[o..o + 4].try_into().unwrap());
        let le64 = |o: usize| u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
        // STATX_BASIC_STATS | STATX_MNT_ID, as Linux always reports.
        assert_eq!(le32(0), 0x17ff);
        assert_eq!(le32(4), 4096);
        assert_eq!(le32(16), 1);
        assert_eq!(
            u16::from_le_bytes([raw[28], raw[29]]) as u32,
            S_IFREG | 0o644
        );
        assert_eq!(le64(40), 10);
        assert_eq!(le64(48), 1);
        let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/sx").unwrap();
        assert_eq!(le64(32), st.ino);
        assert_eq!(le64(112), st.mtime_ns / 1_000_000_000);
        assert_eq!(u64::from(le32(120)), st.mtime_ns % 1_000_000_000);

        assert_eq!(
            env.err("statx", &[AT_FDCWD, p, 0, 0x8000_0000, buf]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("statx", &[AT_FDCWD, p, 0x6000, 0x7ff, buf]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("statx", &[AT_FDCWD, p, 0, 0x7ff, BAD]),
            Errno::EFAULT
        );
        let m = env.cstr("/nope");
        assert_eq!(
            env.err("statx", &[AT_FDCWD, m, 0, 0x7ff, buf]),
            Errno::ENOENT
        );
    });
}

// ============================================================================
// pipes, dup, lseek, positional and vector I/O
// ============================================================================

#[test]
fn pipe2_and_pipe_round_trip_and_reject_bad_input() {
    each_arch(|env| {
        let fds = env.alloc(8);
        env.ok("pipe2", &[fds, O_NONBLOCK | O_CLOEXEC]);
        let (r, w) = (u64::from(env.u32_at(fds)), u64::from(env.u32_at(fds + 4)));
        assert_eq!(env.ok("fcntl", &[r, F_GETFD]), 1);
        assert_eq!(env.read_fd(r, 0), b"");
        let buf = env.alloc(8);
        assert_eq!(env.err("read", &[r, buf, 8]), Errno::EAGAIN);
        env.write_fd(w, b"ping");
        assert_eq!(env.read_fd(r, 16), b"ping");

        assert_eq!(env.err("lseek", &[r, 0, SEEK_CUR]), Errno::ESPIPE);
        assert_eq!(env.err("pread64", &[r, buf, 4, 0]), Errno::ESPIPE);
        assert_eq!(env.err("fsync", &[w]), Errno::EINVAL);
        let st = env.alloc(160);
        env.ok("fstat", &[r, st]);
        assert_eq!(env.stat_fields(st).0 & S_IFMT, S_IFIFO);

        assert_eq!(env.err("pipe2", &[fds, 0x1]), Errno::EINVAL);
        // EFAULT closes both ends: the next descriptor reuses the lowest slots.
        let before = env.ok("dup", &[r]);
        env.ok("close", &[before]);
        assert_eq!(env.err("pipe2", &[BAD, 0]), Errno::EFAULT);
        assert_eq!(env.ok("dup", &[r]), before);

        if env.arch == ArchKind::X86_64 {
            env.ok("pipe", &[fds]);
            let (r2, w2) = (u64::from(env.u32_at(fds)), u64::from(env.u32_at(fds + 4)));
            assert_eq!(env.ok("fcntl", &[r2, F_GETFD]), 0);
            env.write_fd(w2, b"x");
            assert_eq!(env.read_fd(r2, 4), b"x");
        }
    });
}

#[test]
fn dup_dup2_dup3_share_offsets_and_validate() {
    each_arch(|env| {
        env.create("/tmp/d", b"abcdef");
        let fd = env.open("/tmp/d", O_RDONLY, 0);
        let d = env.ok("dup", &[fd]);
        assert_eq!(d, fd + 1);
        assert_eq!(env.read_fd(fd, 2), b"ab");
        assert_eq!(env.read_fd(d, 2), b"cd");
        assert_eq!(env.err("dup", &[999]), Errno::EBADF);

        assert_eq!(env.ok("dup3", &[fd, 40, O_CLOEXEC]), 40);
        assert_eq!(env.ok("fcntl", &[40, F_GETFD]), 1);
        assert_eq!(env.err("dup3", &[fd, fd, 0]), Errno::EINVAL);
        assert_eq!(env.err("dup3", &[fd, 41, 0x1]), Errno::EINVAL);
        assert_eq!(env.err("dup3", &[999, 41, 0]), Errno::EBADF);
        assert_eq!(env.err("dup3", &[fd, -1i64 as u64, 0]), Errno::EBADF);

        if env.arch == ArchKind::X86_64 {
            assert_eq!(env.ok("dup2", &[fd, fd]), fd);
            assert_eq!(env.err("dup2", &[999, 999]), Errno::EBADF);
            assert_eq!(env.ok("dup2", &[fd, 40]), 40);
            assert_eq!(env.ok("fcntl", &[40, F_GETFD]), 0);
            assert_eq!(env.read_fd(40, 2), b"ef");
        }
    });
}

#[test]
fn lseek_pread_pwrite_semantics() {
    each_arch(|env| {
        env.create("/tmp/p", b"0123456789");
        let fd = env.open("/tmp/p", O_RDWR, 0);
        assert_eq!(env.ok("lseek", &[fd, 4, SEEK_SET]), 4);
        assert_eq!(env.ok("lseek", &[fd, 2, SEEK_CUR]), 6);
        assert_eq!(env.ok("lseek", &[fd, -3i64 as u64, SEEK_END]), 7);
        assert_eq!(
            env.err("lseek", &[fd, -1i64 as u64, SEEK_SET]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("lseek", &[fd, -100i64 as u64, SEEK_CUR]),
            Errno::EINVAL
        );
        assert_eq!(env.err("lseek", &[fd, 0, 7]), Errno::EINVAL);
        assert_eq!(env.err("lseek", &[999, 0, SEEK_SET]), Errno::EBADF);

        let buf = env.alloc(16);
        assert_eq!(env.ok("pread64", &[fd, buf, 3, 1]), 3);
        assert_eq!(env.read(buf, 3), b"123");
        assert_eq!(env.ok("lseek", &[fd, 0, SEEK_CUR]), 7);
        assert_eq!(env.ok("pread64", &[fd, buf, 8, 8]), 2);
        assert_eq!(env.ok("pread64", &[fd, buf, 8, 100]), 0);
        assert_eq!(
            env.err("pread64", &[fd, buf, 1, -1i64 as u64]),
            Errno::EINVAL
        );
        assert_eq!(env.err("pread64", &[fd, BAD, 4, 0]), Errno::EFAULT);
        // The loff_t overflow check uses the full count, not the 4 MiB clamp.
        let near_max = i64::MAX as u64 - (1 << 23);
        assert_eq!(
            env.err("pread64", &[fd, buf, 1 << 24, near_max]),
            Errno::EINVAL
        );
        assert_eq!(env.err("pread64", &[fd, buf, u64::MAX, 0]), Errno::EINVAL);

        let data = env.put(b"XY");
        assert_eq!(env.ok("pwrite64", &[fd, data, 2, 0]), 2);
        assert_eq!(env.ok("lseek", &[fd, 0, SEEK_CUR]), 7);
        assert_eq!(env.ok("pread64", &[fd, buf, 4, 0]), 4);
        assert_eq!(env.read(buf, 4), b"XY23");
        assert_eq!(env.err("pwrite64", &[fd, BAD, 2, 0]), Errno::EFAULT);
        assert_eq!(
            env.err("pwrite64", &[fd, data, 1 << 24, near_max]),
            Errno::EINVAL
        );

        // O_APPEND: pwrite appends regardless of offset (Linux behaviour).
        let afd = env.open("/tmp/p", O_WRONLY | O_APPEND, 0);
        assert_eq!(env.ok("pwrite64", &[afd, data, 2, 0]), 2);
        assert_eq!(env.ok("pread64", &[fd, buf, 16, 0]), 12);
        assert_eq!(env.read(buf, 12), b"XY23456789XY");

        let ro = env.open("/tmp/p", O_RDONLY, 0);
        assert_eq!(env.err("pwrite64", &[ro, data, 2, 0]), Errno::EBADF);
        assert_eq!(env.err("pread64", &[afd, buf, 2, 0]), Errno::EBADF);
        let dir = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        assert_eq!(env.err("pread64", &[dir, buf, 2, 0]), Errno::EISDIR);
        assert_eq!(env.err("read", &[dir, buf, 2]), Errno::EISDIR);
    });
}

fn put_iovecs(env: &Env, parts: &[(u64, u64)]) -> u64 {
    let mut raw = Vec::new();
    for &(base, len) in parts {
        raw.extend_from_slice(&base.to_le_bytes());
        raw.extend_from_slice(&len.to_le_bytes());
    }
    env.put(&raw)
}

#[test]
fn readv_preadv_pwritev_scatter_gather() {
    each_arch(|env| {
        env.create("/tmp/v", b"abcdefghij");
        let fd = env.open("/tmp/v", O_RDWR, 0);
        let (a, b) = (env.alloc(3), env.alloc(4));
        let iov = put_iovecs(env, &[(a, 3), (b, 4)]);
        assert_eq!(env.ok("readv", &[fd, iov, 2]), 7);
        assert_eq!(
            (env.read(a, 3), env.read(b, 4)),
            (b"abc".to_vec(), b"defg".to_vec())
        );
        assert_eq!(env.ok("readv", &[fd, iov, 2]), 3);
        assert_eq!(env.read(a, 3), b"hij");
        assert_eq!(env.ok("readv", &[fd, iov, 0]), 0);

        assert_eq!(env.ok("preadv", &[fd, iov, 2, 1]), 7);
        assert_eq!(
            (env.read(a, 3), env.read(b, 4)),
            (b"bcd".to_vec(), b"efgh".to_vec())
        );
        assert_eq!(env.ok("lseek", &[fd, 0, SEEK_CUR]), 10);

        let (x, y) = (env.put(b"12"), env.put(b"345"));
        let wiov = put_iovecs(env, &[(x, 2), (y, 3)]);
        assert_eq!(env.ok("pwritev", &[fd, wiov, 2, 4]), 5);
        let buf = env.alloc(16);
        assert_eq!(env.ok("pread64", &[fd, buf, 16, 0]), 10);
        assert_eq!(env.read(buf, 10), b"abcd12345j");
        assert_eq!(env.ok("lseek", &[fd, 0, SEEK_CUR]), 10);

        assert_eq!(env.err("readv", &[fd, iov, 1025]), Errno::EINVAL);
        assert_eq!(env.err("readv", &[fd, BAD, 2]), Errno::EFAULT);
        let huge = put_iovecs(env, &[(a, u64::MAX)]);
        assert_eq!(env.err("readv", &[fd, huge, 1]), Errno::EINVAL);
        assert_eq!(
            env.err("preadv", &[fd, iov, 2, -1i64 as u64]),
            Errno::EINVAL
        );
        assert_eq!(env.err("pwritev", &[fd, BAD, 1, 0]), Errno::EFAULT);
        let fds = env.alloc(8);
        env.ok("pipe2", &[fds, 0]);
        let r = u64::from(env.u32_at(fds));
        assert_eq!(env.err("preadv", &[r, iov, 2, 0]), Errno::ESPIPE);
    });
}

// ============================================================================
// getdents64, getcwd, chdir, fchdir
// ============================================================================

fn parse_dirents(raw: &[u8]) -> Vec<(u64, u64, u8, String)> {
    let mut out = Vec::new();
    let mut off = 0;
    while off < raw.len() {
        let ino = u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
        let d_off = u64::from_le_bytes(raw[off + 8..off + 16].try_into().unwrap());
        let reclen = u16::from_le_bytes([raw[off + 16], raw[off + 17]]) as usize;
        assert_eq!(reclen % 8, 0, "d_reclen must be 8-byte aligned");
        let d_type = raw[off + 18];
        let name_bytes = &raw[off + 19..off + reclen];
        let nul = name_bytes.iter().position(|&b| b == 0).expect("NUL");
        out.push((
            ino,
            d_off,
            d_type,
            String::from_utf8(name_bytes[..nul].to_vec()).unwrap(),
        ));
        off += reclen;
    }
    out
}

#[test]
fn getdents64_resumes_across_small_buffers() {
    each_arch(|env| {
        let p = env.cstr("/tmp/dir");
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        let mut expect = BTreeSet::from([".".to_owned(), "..".to_owned()]);
        for i in 0..7 {
            env.create(&format!("/tmp/dir/file{i}"), b"");
            expect.insert(format!("file{i}"));
        }
        let sub = env.cstr("/tmp/dir/sub");
        env.ok("mkdirat", &[AT_FDCWD, sub, 0o755]);
        expect.insert("sub".to_owned());

        let fd = env.open("/tmp/dir", O_RDONLY | env.o_directory(), 0);
        let buf = env.alloc(4096);
        // Too small for a single record.
        assert_eq!(env.err("getdents64", &[fd, buf, 10]), Errno::EINVAL);
        // Bad buffer: EFAULT without consuming entries.
        assert_eq!(env.err("getdents64", &[fd, BAD, 4096]), Errno::EFAULT);

        let mut seen = Vec::new();
        loop {
            let n = env.ok("getdents64", &[fd, buf, 64]) as usize;
            if n == 0 {
                break;
            }
            assert!(n <= 64);
            for (_, _, d_type, name) in parse_dirents(&env.read(buf, n)) {
                let want = if name.starts_with("file") { 8 } else { 4 };
                assert_eq!(d_type, want, "{name}");
                seen.push(name);
            }
        }
        assert_eq!(
            seen.len(),
            expect.len(),
            "each entry exactly once: {seen:?}"
        );
        assert_eq!(seen.into_iter().collect::<BTreeSet<_>>(), expect);

        // Rewind and read everything in one call; d_off is a resumable cookie.
        env.ok("lseek", &[fd, 0, SEEK_SET]);
        let n = env.ok("getdents64", &[fd, buf, 4096]) as usize;
        let all = parse_dirents(&env.read(buf, n));
        assert_eq!(all.len(), expect.len());
        env.ok("lseek", &[fd, all[2].1, SEEK_SET]);
        let n = env.ok("getdents64", &[fd, buf, 4096]) as usize;
        assert_eq!(parse_dirents(&env.read(buf, n)).len(), expect.len() - 3);

        let file = env.open("/tmp/dir/file0", O_RDONLY, 0);
        assert_eq!(env.err("getdents64", &[file, buf, 4096]), Errno::ENOTDIR);
        assert_eq!(env.err("getdents64", &[999, buf, 4096]), Errno::EBADF);
    });
}

#[test]
fn getdents64_unlink_while_iterating_returns_every_entry_once() {
    each_arch(|env| {
        let p = env.cstr("/tmp/gd");
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        for i in 0..20 {
            env.create(&format!("/tmp/gd/f{i:02}"), b"");
        }
        let fd = env.open("/tmp/gd", O_RDONLY | env.o_directory(), 0);
        let buf = env.alloc(96);
        let mut seen = Vec::new();
        loop {
            let n = env.ok("getdents64", &[fd, buf, 96]) as usize;
            if n == 0 {
                break;
            }
            for (_, _, _, name) in parse_dirents(&env.read(buf, n)) {
                if name != "." && name != ".." {
                    let c = env.cstr(&name);
                    env.ok("unlinkat", &[fd, c, 0]);
                    seen.push(name);
                }
            }
        }
        seen.sort();
        let want: Vec<String> = (0..20).map(|i| format!("f{i:02}")).collect();
        assert_eq!(seen, want, "busybox rm -r pattern");
        env.ok("unlinkat", &[AT_FDCWD, p, AT_REMOVEDIR]);
    });
}

#[test]
fn getcwd_chdir_fchdir() {
    each_arch(|env| {
        let buf = env.alloc(256);
        assert_eq!(env.ok("getcwd", &[buf, 256]), 2);
        assert_eq!(env.read(buf, 2), b"/\0");
        let p = env.cstr("/tmp/a");
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        env.ok("chdir", &[p]);
        assert_eq!(env.ok("getcwd", &[buf, 256]), 7);
        assert_eq!(env.read(buf, 7), b"/tmp/a\0");
        assert_eq!(env.err("getcwd", &[buf, 6]), Errno::ERANGE);
        assert_eq!(env.err("getcwd", &[BAD, 256]), Errno::EFAULT);

        // Relative paths now resolve under /tmp/a.
        env.create("rel", b"r");
        let (_, size, ..) = env.stat_path("/tmp/a/rel", 0);
        assert_eq!(size, 1);

        let missing = env.cstr("/nope");
        assert_eq!(env.err("chdir", &[missing]), Errno::ENOENT);
        let file = env.cstr("/tmp/a/rel");
        assert_eq!(env.err("chdir", &[file]), Errno::ENOTDIR);
        assert_eq!(env.err("chdir", &[BAD]), Errno::EFAULT);

        let tmpfd = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        env.ok("fchdir", &[tmpfd]);
        assert_eq!(env.ok("getcwd", &[buf, 256]), 5);
        assert_eq!(env.read(buf, 5), b"/tmp\0");
        let ffd = env.open("/tmp/a/rel", O_RDONLY, 0);
        assert_eq!(env.err("fchdir", &[ffd]), Errno::ENOTDIR);
        assert_eq!(env.err("fchdir", &[999]), Errno::EBADF);
    });
}

// ============================================================================
// Namespace mutations
// ============================================================================

#[test]
fn mkdirat_unlinkat_errnos_and_dirfd_resolution() {
    each_arch(|env| {
        let dirfd = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        let d = env.cstr("d");
        env.ok("mkdirat", &[dirfd, d, 0o777]);
        let (mode, ..) = env.stat_path("/tmp/d", 0);
        assert_eq!(mode, S_IFDIR | 0o755, "umask 022 applied");
        assert_eq!(env.err("mkdirat", &[dirfd, d, 0o755]), Errno::EEXIST);
        env.create("/tmp/d/f", b"");
        assert_eq!(
            env.err("unlinkat", &[dirfd, d, AT_REMOVEDIR]),
            Errno::ENOTEMPTY
        );
        assert_eq!(env.err("unlinkat", &[dirfd, d, 0]), Errno::EISDIR);
        let f = env.cstr("d/f");
        assert_eq!(
            env.err("unlinkat", &[dirfd, f, AT_REMOVEDIR]),
            Errno::ENOTDIR
        );
        assert_eq!(env.err("unlinkat", &[dirfd, f, 0x1]), Errno::EINVAL);
        env.ok("unlinkat", &[dirfd, f, 0]);
        assert_eq!(env.err("unlinkat", &[dirfd, f, 0]), Errno::ENOENT);
        env.ok("unlinkat", &[dirfd, d, AT_REMOVEDIR]);
        let missing = env.cstr("/tmp/missing/x");
        assert_eq!(
            env.err("mkdirat", &[AT_FDCWD, missing, 0o755]),
            Errno::ENOENT
        );
        let empty = env.cstr("");
        assert_eq!(env.err("mkdirat", &[AT_FDCWD, empty, 0o755]), Errno::ENOENT);
        assert_eq!(env.err("mkdirat", &[AT_FDCWD, BAD, 0o755]), Errno::EFAULT);

        // dirfd must be a directory; absolute paths ignore it.
        env.create("/tmp/plain", b"");
        let ffd = env.open("/tmp/plain", O_RDONLY, 0);
        assert_eq!(env.err("mkdirat", &[ffd, d, 0o755]), Errno::ENOTDIR);
        assert_eq!(env.err("mkdirat", &[999, d, 0o755]), Errno::EBADF);
        let abs = env.cstr("/tmp/abs");
        env.ok("mkdirat", &[999, abs, 0o755]);

        if env.arch == ArchKind::X86_64 {
            let p = env.cstr("/tmp/x86");
            env.ok("mkdir", &[p, 0o700]);
            assert_eq!(env.err("mkdir", &[p, 0o700]), Errno::EEXIST);
            assert_eq!(env.err("unlink", &[p]), Errno::EISDIR);
            env.ok("rmdir", &[p]);
            assert_eq!(env.err("rmdir", &[p]), Errno::ENOENT);
            let plain = env.cstr("/tmp/plain");
            assert_eq!(env.err("rmdir", &[plain]), Errno::ENOTDIR);
            env.ok("unlink", &[plain]);
        }
    });
}

#[test]
fn renameat2_flags_and_cross_dirfd_paths() {
    each_arch(|env| {
        for d in ["/tmp/a", "/tmp/b"] {
            let p = env.cstr(d);
            env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        }
        env.create("/tmp/a/one", b"1");
        env.create("/tmp/b/two", b"22");
        let afd = env.open("/tmp/a", O_RDONLY | env.o_directory(), 0);
        let bfd = env.open("/tmp/b", O_RDONLY | env.o_directory(), 0);
        let (one, two) = (env.cstr("one"), env.cstr("two"));

        assert_eq!(
            env.err("renameat2", &[afd, one, bfd, two, 1]),
            Errno::EEXIST
        );
        // RENAME_EXCHANGE swaps the two names (twice, back to where they were).
        env.ok("renameat2", &[afd, one, bfd, two, 2]);
        assert_eq!(env.stat_path("/tmp/a/one", 0).1, 2);
        env.ok("renameat2", &[afd, one, bfd, two, 2]);
        env.ok("renameat2", &[afd, one, bfd, two, 0]);
        assert_eq!(env.stat_path("/tmp/b/two", 0).1, 1);
        env.create("/tmp/a/one", b"22");
        assert_eq!(
            env.err("renameat2", &[afd, one, bfd, two, 3]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("renameat2", &[afd, one, bfd, two, 4]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("renameat2", &[afd, one, bfd, two, 8]),
            Errno::EINVAL
        );

        let moved = env.cstr("moved");
        env.ok("renameat", &[afd, one, bfd, moved]);
        assert_eq!(env.stat_path("/tmp/b/moved", 0).1, 2);
        assert_eq!(env.err("renameat", &[afd, one, bfd, moved]), Errno::ENOENT);
        assert_eq!(env.err("renameat", &[afd, BAD, bfd, moved]), Errno::EFAULT);
        assert_eq!(env.err("renameat", &[999, one, bfd, moved]), Errno::EBADF);

        // Directory over non-empty directory -> ENOTEMPTY; file over directory -> EISDIR.
        let (a, b) = (env.cstr("/tmp/a"), env.cstr("/tmp/b"));
        assert_eq!(
            env.err("renameat2", &[AT_FDCWD, a, AT_FDCWD, b, 0]),
            Errno::ENOTEMPTY
        );
        let moved_abs = env.cstr("/tmp/b/moved");
        assert_eq!(
            env.err("renameat2", &[AT_FDCWD, moved_abs, AT_FDCWD, a, 0]),
            Errno::EISDIR
        );

        if env.arch == ArchKind::X86_64 {
            let dst = env.cstr("/tmp/renamed");
            env.ok("rename", &[moved_abs, dst]);
            assert_eq!(env.stat_path("/tmp/renamed", 0).1, 2);
            assert_eq!(env.err("rename", &[moved_abs, dst]), Errno::ENOENT);
        }
    });
}

#[test]
fn symlinkat_readlinkat_linkat() {
    each_arch(|env| {
        env.create("/tmp/t", b"data");
        let dirfd = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        let (target, link) = (env.cstr("t"), env.cstr("sl"));
        env.ok("symlinkat", &[target, dirfd, link]);
        assert_eq!(env.err("symlinkat", &[target, dirfd, link]), Errno::EEXIST);
        let empty = env.cstr("");
        assert_eq!(env.err("symlinkat", &[empty, dirfd, link]), Errno::ENOENT);

        let buf = env.alloc(64);
        assert_eq!(env.ok("readlinkat", &[dirfd, link, buf, 64]), 1);
        assert_eq!(env.read(buf, 1), b"t");
        assert_eq!(env.err("readlinkat", &[dirfd, link, buf, 0]), Errno::EINVAL);
        assert_eq!(
            env.err("readlinkat", &[dirfd, target, buf, 64]),
            Errno::EINVAL
        );
        let missing = env.cstr("none");
        assert_eq!(
            env.err("readlinkat", &[dirfd, missing, buf, 64]),
            Errno::ENOENT
        );
        assert_eq!(
            env.err("readlinkat", &[dirfd, link, BAD, 64]),
            Errno::EFAULT
        );
        let long_t = env.cstr("abcdefgh");
        let long_l = env.cstr("/tmp/long");
        env.ok("symlinkat", &[long_t, AT_FDCWD, long_l]);
        assert_eq!(env.ok("readlinkat", &[AT_FDCWD, long_l, buf, 3]), 3);
        assert_eq!(env.read(buf, 3), b"abc");

        // linkat: hard link shares the inode and bumps nlink.
        let hard = env.cstr("hard");
        env.ok("linkat", &[dirfd, target, dirfd, hard, 0]);
        let (_, _, nlink, ino) = env.stat_path("/tmp/t", 0);
        assert_eq!(nlink, 2);
        assert_eq!(env.stat_path("/tmp/hard", 0).3, ino);
        assert_eq!(
            env.err("linkat", &[dirfd, target, dirfd, hard, 0]),
            Errno::EEXIST
        );
        assert_eq!(
            env.err("linkat", &[dirfd, missing, dirfd, hard, 0]),
            Errno::ENOENT
        );
        assert_eq!(
            env.err("linkat", &[dirfd, target, dirfd, hard, 0x1]),
            Errno::EINVAL
        );
        let dir = env.cstr("/tmp");
        let dlink = env.cstr("/tmp/dlink");
        assert_eq!(
            env.err("linkat", &[AT_FDCWD, dir, AT_FDCWD, dlink, 0]),
            Errno::EPERM
        );
        // Without AT_SYMLINK_FOLLOW the link names the symlink; with it, the target.
        let (l1, l2) = (env.cstr("l_nofollow"), env.cstr("l_follow"));
        env.ok("linkat", &[dirfd, link, dirfd, l1, 0]);
        env.ok("linkat", &[dirfd, link, dirfd, l2, AT_SYMLINK_FOLLOW]);
        assert_eq!(
            env.stat_path("/tmp/l_nofollow", AT_SYMLINK_NOFOLLOW).0 & S_IFMT,
            S_IFLNK
        );
        assert_eq!(env.stat_path("/tmp/l_follow", AT_SYMLINK_NOFOLLOW).3, ino);

        if env.arch == ArchKind::X86_64 {
            let (t, l) = (env.cstr("/tmp/t"), env.cstr("/tmp/x86sym"));
            env.ok("symlink", &[t, l]);
            assert_eq!(env.ok("readlink", &[l, buf, 64]), 6);
            assert_eq!(env.read(buf, 6), b"/tmp/t");
            let h = env.cstr("/tmp/x86hard");
            env.ok("link", &[t, h]);
            assert_eq!(env.stat_path("/tmp/t", 0).2, 4);
            assert_eq!(env.err("link", &[t, h]), Errno::EEXIST);
        }
    });
}

// ============================================================================
// Metadata: chmod, chown, umask, truncate, access
// ============================================================================

#[test]
fn chmod_chown_umask_truncate() {
    each_arch(|env| {
        env.create("/tmp/m", b"0123456789");
        let p = env.cstr("/tmp/m");
        env.ok("fchmodat", &[AT_FDCWD, p, 0o4711]);
        assert_eq!(env.stat_path("/tmp/m", 0).0, S_IFREG | 0o4711);
        let fd = env.open("/tmp/m", O_RDWR, 0);
        env.ok("fchmod", &[fd, 0o600]);
        assert_eq!(env.stat_path("/tmp/m", 0).0, S_IFREG | 0o600);
        assert_eq!(env.err("fchmod", &[999, 0o600]), Errno::EBADF);
        let missing = env.cstr("/tmp/none");
        assert_eq!(
            env.err("fchmodat", &[AT_FDCWD, missing, 0o600]),
            Errno::ENOENT
        );

        env.ok("fchownat", &[AT_FDCWD, p, 1000, u64::from(u32::MAX), 0]);
        let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/m").unwrap();
        assert_eq!((st.uid, st.gid), (1000, 0));
        env.ok("fchown", &[fd, u64::from(u32::MAX), 50]);
        let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/m").unwrap();
        assert_eq!((st.uid, st.gid), (1000, 50));
        let empty = env.cstr("");
        env.ok("fchownat", &[fd, empty, 7, 7, AT_EMPTY_PATH]);
        let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/m").unwrap();
        assert_eq!((st.uid, st.gid), (7, 7));
        assert_eq!(
            env.err("fchownat", &[AT_FDCWD, p, 0, 0, 0x1]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("fchownat", &[AT_FDCWD, missing, 0, 0, 0]),
            Errno::ENOENT
        );

        assert_eq!(env.ok("umask", &[0o077]), 0o022);
        assert_eq!(env.ok("umask", &[0o7022]), 0o077);
        let nd = env.cstr("/tmp/um");
        env.ok("mkdirat", &[AT_FDCWD, nd, 0o777]);
        assert_eq!(env.stat_path("/tmp/um", 0).0, S_IFDIR | 0o755);

        env.ok("ftruncate", &[fd, 3]);
        assert_eq!(env.stat_path("/tmp/m", 0).1, 3);
        env.ok("truncate", &[p, 4096]);
        assert_eq!(env.stat_path("/tmp/m", 0).1, 4096);
        assert_eq!(env.err("ftruncate", &[fd, -1i64 as u64]), Errno::EINVAL);
        let ro = env.open("/tmp/m", O_RDONLY, 0);
        assert_eq!(env.err("ftruncate", &[ro, 0]), Errno::EINVAL);
        assert_eq!(env.err("ftruncate", &[999, 0]), Errno::EBADF);
        let dir = env.cstr("/tmp");
        assert_eq!(env.err("truncate", &[dir, 0]), Errno::EISDIR);
        assert_eq!(env.err("truncate", &[missing, 0]), Errno::ENOENT);
        assert_eq!(env.err("truncate", &[BAD, 0]), Errno::EFAULT);

        if env.arch == ArchKind::X86_64 {
            env.ok("chmod", &[p, 0o640]);
            assert_eq!(env.stat_path("/tmp/m", 0).0, S_IFREG | 0o640);
            env.ok("chown", &[p, 3, 4]);
            let (t, l) = (env.cstr("/tmp/m"), env.cstr("/tmp/msym"));
            env.ok("symlinkat", &[t, AT_FDCWD, l]);
            env.ok("lchown", &[l, 9, 9]);
            let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/m").unwrap();
            assert_eq!((st.uid, st.gid), (3, 4));
            let ls = env
                .vfs
                .lstat(&env.thread, env.fs_ctx, b"/tmp/msym")
                .unwrap();
            assert_eq!((ls.uid, ls.gid), (9, 9));
            let c = env.cstr("/tmp/created");
            let cfd = env.ok("creat", &[c, 0o600]);
            assert_eq!(env.write_fd(cfd, b"zz"), 2);
            let buf = env.alloc(4);
            assert_eq!(env.err("read", &[cfd, buf, 2]), Errno::EBADF);
        }
    });
}

#[test]
fn faccessat_family_root_semantics() {
    each_arch(|env| {
        env.create("/tmp/r", b"");
        let p = env.cstr("/tmp/r");
        env.ok("fchmodat", &[AT_FDCWD, p, 0o644]);
        for mode in [0, 4, 2, 6] {
            assert_eq!(env.ok("faccessat", &[AT_FDCWD, p, mode]), 0);
        }
        assert_eq!(env.err("faccessat", &[AT_FDCWD, p, 1]), Errno::EACCES);
        env.ok("fchmodat", &[AT_FDCWD, p, 0o744]);
        assert_eq!(env.ok("faccessat", &[AT_FDCWD, p, 1]), 0);
        let dir = env.cstr("/tmp");
        assert_eq!(env.ok("faccessat", &[AT_FDCWD, dir, 7]), 0);
        assert_eq!(env.err("faccessat", &[AT_FDCWD, p, 8]), Errno::EINVAL);
        let missing = env.cstr("/tmp/none");
        assert_eq!(env.err("faccessat", &[AT_FDCWD, missing, 0]), Errno::ENOENT);
        assert_eq!(env.err("faccessat", &[AT_FDCWD, BAD, 0]), Errno::EFAULT);
        let null = env.cstr("/dev/null");
        assert_eq!(env.ok("faccessat", &[AT_FDCWD, null, 6]), 0);

        // faccessat2 flags: a dangling symlink exists only without following.
        let (t, l) = (env.cstr("/tmp/gone"), env.cstr("/tmp/dangle"));
        env.ok("symlinkat", &[t, AT_FDCWD, l]);
        assert_eq!(env.err("faccessat2", &[AT_FDCWD, l, 0, 0]), Errno::ENOENT);
        assert_eq!(
            env.ok("faccessat2", &[AT_FDCWD, l, 0, AT_SYMLINK_NOFOLLOW]),
            0
        );
        assert_eq!(env.err("faccessat2", &[AT_FDCWD, l, 0, 0x1]), Errno::EINVAL);
        let fd = env.open("/tmp/r", O_RDONLY, 0);
        let empty = env.cstr("");
        assert_eq!(env.ok("faccessat2", &[fd, empty, 4, AT_EMPTY_PATH]), 0);
        assert_eq!(env.err("faccessat2", &[fd, empty, 4, 0]), Errno::ENOENT);

        if env.arch == ArchKind::X86_64 {
            assert_eq!(env.ok("access", &[p, 5]), 0);
            assert_eq!(env.err("access", &[missing, 0]), Errno::ENOENT);
        }
    });
}

// ============================================================================
// fsync, eventfd, utimensat, statfs, sendfile
// ============================================================================

#[test]
fn fsync_fdatasync_by_file_kind() {
    each_arch(|env| {
        env.create("/tmp/s", b"x");
        let fd = env.open("/tmp/s", O_RDWR, 0);
        let dir = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        for name in ["fsync", "fdatasync"] {
            assert_eq!(env.ok(name, &[fd]), 0);
            assert_eq!(env.ok(name, &[dir]), 0);
            assert_eq!(env.err(name, &[999]), Errno::EBADF);
        }
        let null = env.open("/dev/null", O_RDWR, 0);
        assert_eq!(env.err("fsync", &[null]), Errno::EINVAL);
        assert_eq!(env.err("fdatasync", &[null]), Errno::EINVAL);

        // O_PATH -> EBADF for both fsync and fdatasync.
        let opath = env.open("/tmp/s", rvisor_kernel_fs::O_PATH as u64, 0);
        assert_eq!(env.err("fsync", &[opath]), Errno::EBADF);
        assert_eq!(env.err("fdatasync", &[opath]), Errno::EBADF);

        // MEMFD -> 0, UNIX_SOCKET -> EINVAL.
        let memfd = env
            .vfs
            .create_anon_fd(
                &env.thread,
                &env.fds,
                rvisor_kernel_fs::FileKind::MEMFD,
                rvisor_kernel_fs::OpenFlags::RDWR,
                1,
                0,
            )
            .unwrap() as u64;
        assert_eq!(env.ok("fsync", &[memfd]), 0);
        assert_eq!(env.ok("fdatasync", &[memfd]), 0);

        let sock = env
            .vfs
            .create_anon_fd(
                &env.thread,
                &env.fds,
                rvisor_kernel_fs::FileKind::UNIX_SOCKET,
                rvisor_kernel_fs::OpenFlags::RDWR,
                1,
                0,
            )
            .unwrap() as u64;
        assert_eq!(env.err("fsync", &[sock]), Errno::EINVAL);
        assert_eq!(env.err("fdatasync", &[sock]), Errno::EINVAL);
    });
}

#[test]
fn fsync_fdatasync_custom_file_ops_dispatch() {
    use rvisor_kernel_fs::{FileKind, FileOpContext, FileOps, OpenFlags};
    use rvisor_kernel_table::held_lock_count;
    use std::sync::Mutex;

    const TEST_SYNC_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE + 9);
    const TEST_DEFAULT_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE + 10);

    struct SyncOps {
        seen: Mutex<Vec<bool>>,
        err: Mutex<Option<Errno>>,
    }
    impl FileOps for SyncOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Ok(0)
        }
        fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
            Ok(data.len())
        }
        fn fsync(&self, _ctx: &FileOpContext<'_>, datasync: bool) -> Result<(), Errno> {
            assert_eq!(held_lock_count(), 0);
            self.seen.lock().unwrap().push(datasync);
            if let Some(e) = *self.err.lock().unwrap() {
                return Err(e);
            }
            Ok(())
        }
    }

    struct DefaultOps;
    impl FileOps for DefaultOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Ok(0)
        }
        fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
            Ok(data.len())
        }
    }

    each_arch(|env| {
        let sync_ops = Arc::new(SyncOps {
            seen: Mutex::new(Vec::new()),
            err: Mutex::new(None),
        });
        env.vfs
            .register_file_ops(TEST_SYNC_KIND, Arc::clone(&sync_ops) as Arc<dyn FileOps>);
        env.vfs
            .register_file_ops(TEST_DEFAULT_KIND, Arc::new(DefaultOps));

        let fd = env
            .vfs
            .create_anon_fd(
                &env.thread,
                &env.fds,
                TEST_SYNC_KIND,
                OpenFlags::RDWR,
                123,
                456,
            )
            .unwrap() as u64;

        assert_eq!(env.ok("fsync", &[fd]), 0);
        assert_eq!(env.ok("fdatasync", &[fd]), 0);
        assert_eq!(*sync_ops.seen.lock().unwrap(), vec![false, true]);

        *sync_ops.err.lock().unwrap() = Some(Errno::EIO);
        assert_eq!(env.err("fsync", &[fd]), Errno::EIO);
        assert_eq!(env.err("fdatasync", &[fd]), Errno::EIO);
        *sync_ops.err.lock().unwrap() = None;

        // O_PATH on custom kind -> EBADF without invoking FileOps::fsync.
        sync_ops.seen.lock().unwrap().clear();
        let opath_fd = env
            .vfs
            .create_anon_fd(
                &env.thread,
                &env.fds,
                TEST_SYNC_KIND,
                OpenFlags::PATH,
                123,
                456,
            )
            .unwrap() as u64;
        assert_eq!(env.err("fsync", &[opath_fd]), Errno::EBADF);
        assert_eq!(env.err("fdatasync", &[opath_fd]), Errno::EBADF);
        assert!(sync_ops.seen.lock().unwrap().is_empty());

        // Default FileOps::fsync -> EINVAL.
        let def_fd = env
            .vfs
            .create_anon_fd(
                &env.thread,
                &env.fds,
                TEST_DEFAULT_KIND,
                OpenFlags::RDWR,
                1,
                0,
            )
            .unwrap() as u64;
        assert_eq!(env.err("fsync", &[def_fd]), Errno::EINVAL);
        assert_eq!(env.err("fdatasync", &[def_fd]), Errno::EINVAL);
    });
}

#[test]
fn eventfd2_counter_and_flags() {
    each_arch(|env| {
        let efd = env.ok("eventfd2", &[3, O_NONBLOCK | O_CLOEXEC]);
        assert_eq!(env.ok("fcntl", &[efd, F_GETFD]), 1);
        let v = env.put(&4u64.to_le_bytes());
        assert_eq!(env.ok("write", &[efd, v, 8]), 8);
        assert_eq!(env.read_fd(efd, 8), 7u64.to_le_bytes());
        let buf = env.alloc(8);
        assert_eq!(env.err("read", &[efd, buf, 8]), Errno::EAGAIN);
        assert_eq!(env.err("eventfd2", &[0, 0x2]), Errno::EINVAL);

        let sem = env.ok("eventfd2", &[2, 1 | O_NONBLOCK]);
        assert_eq!(env.read_fd(sem, 8), 1u64.to_le_bytes());

        if env.arch == ArchKind::X86_64 {
            let e = env.ok("eventfd", &[5]);
            assert_eq!(env.ok("fcntl", &[e, F_GETFD]), 0);
            assert_eq!(env.read_fd(e, 8), 5u64.to_le_bytes());
        }
    });
}

#[test]
fn utimensat_times_omit_now_and_fd_forms() {
    each_arch(|env| {
        env.create("/tmp/u", b"");
        let p = env.cstr("/tmp/u");
        let mut times = Vec::new();
        for (sec, nsec) in [(1_000i64, 5i64), (2_000, 6)] {
            times.extend_from_slice(&sec.to_le_bytes());
            times.extend_from_slice(&nsec.to_le_bytes());
        }
        let t = env.put(&times);
        env.ok("utimensat", &[AT_FDCWD, p, t, 0]);
        let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/u").unwrap();
        assert_eq!(st.atime_ns, 1_000_000_000_005);
        assert_eq!(st.mtime_ns, 2_000_000_000_006);

        // UTIME_OMIT on atime, explicit mtime through a NULL path on an fd.
        let mut omit = Vec::new();
        omit.extend_from_slice(&0i64.to_le_bytes());
        omit.extend_from_slice(&UTIME_OMIT.to_le_bytes());
        omit.extend_from_slice(&3_000i64.to_le_bytes());
        omit.extend_from_slice(&0i64.to_le_bytes());
        let o = env.put(&omit);
        let fd = env.open("/tmp/u", O_RDWR, 0);
        env.ok("utimensat", &[fd, 0, o, 0]);
        let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/u").unwrap();
        assert_eq!(st.atime_ns, 1_000_000_000_005);
        assert_eq!(st.mtime_ns, 3_000_000_000_000);

        // NULL times = now (host realtime clock is far past 3000 s).
        env.ok("utimensat", &[AT_FDCWD, p, 0, 0]);
        let st = env.vfs.stat(&env.thread, env.fs_ctx, b"/tmp/u").unwrap();
        assert!(st.mtime_ns > 3_000_000_000_000);

        let mut bad = times.clone();
        bad[8..16].copy_from_slice(&1_000_000_000i64.to_le_bytes());
        let b = env.put(&bad);
        assert_eq!(env.err("utimensat", &[AT_FDCWD, p, b, 0]), Errno::EINVAL);
        assert_eq!(env.err("utimensat", &[AT_FDCWD, p, t, 0x1]), Errno::EINVAL);
        assert_eq!(
            env.err("utimensat", &[fd, 0, t, AT_SYMLINK_NOFOLLOW]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("utimensat", &[fd, 0, t, AT_EMPTY_PATH]),
            Errno::EINVAL
        );
        assert_eq!(env.err("utimensat", &[AT_FDCWD, p, BAD, 0]), Errno::EFAULT);
        let missing = env.cstr("/tmp/none");
        assert_eq!(
            env.err("utimensat", &[AT_FDCWD, missing, t, 0]),
            Errno::ENOENT
        );
        assert_eq!(env.err("utimensat", &[999, 0, t, 0]), Errno::EBADF);
    });
}

#[test]
fn statfs_fstatfs_magic_and_exact_size() {
    each_arch(|env| {
        let buf = env.alloc(136);
        env.write(buf, &[0xAA; 136]);
        let p = env.cstr("/tmp");
        env.ok("statfs", &[p, buf]);
        let raw = env.read(buf, 136);
        assert!(
            raw[120..].iter().all(|&b| b == 0xAA),
            "struct statfs is 120 bytes"
        );
        assert_eq!(
            u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            0x0102_1994
        );
        assert_eq!(u64::from_le_bytes(raw[8..16].try_into().unwrap()), 4096);
        assert_eq!(u64::from_le_bytes(raw[64..72].try_into().unwrap()), 255);

        let dev = env.cstr("/dev");
        env.ok("statfs", &[dev, buf]);
        let flags = env.u64_at(buf + 80);
        assert_eq!(flags & 1, 1, "devfs is mounted read-only");

        let fds = env.alloc(8);
        env.ok("pipe2", &[fds, 0]);
        let r = u64::from(env.u32_at(fds));
        env.ok("fstatfs", &[r, buf]);
        assert_eq!(env.u64_at(buf), 0x5049_5045);
        let ext = env.open("/img/base.bin", O_RDONLY, 0);
        env.ok("fstatfs", &[ext, buf]);
        assert_eq!(env.u64_at(buf), 0x794c_7630);

        let missing = env.cstr("/none");
        assert_eq!(env.err("statfs", &[missing, buf]), Errno::ENOENT);
        assert_eq!(env.err("statfs", &[p, BAD]), Errno::EFAULT);
        assert_eq!(env.err("fstatfs", &[999, buf]), Errno::EBADF);
    });
}

#[test]
fn sendfile_file_to_pipe_with_and_without_offset() {
    each_arch(|env| {
        env.create("/tmp/src", b"0123456789");
        let src = env.open("/tmp/src", O_RDONLY, 0);
        let fds = env.alloc(8);
        env.ok("pipe2", &[fds, O_NONBLOCK]);
        let (r, w) = (u64::from(env.u32_at(fds)), u64::from(env.u32_at(fds + 4)));

        assert_eq!(env.ok("sendfile", &[w, src, 0, 4]), 4);
        assert_eq!(env.read_fd(r, 16), b"0123");
        assert_eq!(env.ok("lseek", &[src, 0, SEEK_CUR]), 4);

        let off = env.put(&6u64.to_le_bytes());
        assert_eq!(env.ok("sendfile", &[w, src, off, 100]), 4);
        assert_eq!(env.read_fd(r, 16), b"6789");
        assert_eq!(env.u64_at(off), 10);
        assert_eq!(env.ok("lseek", &[src, 0, SEEK_CUR]), 4);

        assert_eq!(env.err("sendfile", &[w, w, 0, 4]), Errno::EBADF);
        assert_eq!(env.err("sendfile", &[src, src, 0, 4]), Errno::EBADF);
        assert_eq!(env.err("sendfile", &[w, r, 0, 4]), Errno::EINVAL);
        assert_eq!(env.err("sendfile", &[w, src, BAD, 4]), Errno::EFAULT);
        assert_eq!(env.err("sendfile", &[999, src, 0, 4]), Errno::EBADF);
    });
}

// ============================================================================
// File-backed mmap and madvise
// ============================================================================

fn mmap(env: &mut Env, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> SyscallOutcome {
    env.call("mmap", &[0, len, prot, flags, fd, off])
}

#[test]
fn mmap_extentfs_file_private_and_shared() {
    each_arch(|env| {
        let fd = env.open("/img/base.bin", O_RDWR, 0);
        let SyscallOutcome::Return(private) =
            mmap(env, 3 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0)
        else {
            panic!("private file mmap");
        };
        assert!(env.read(private, 16).iter().all(|&b| b == 0x11));
        assert!(env.read(private + 2 * PAGE, 16).iter().all(|&b| b == 0x33));
        env.write(private, &[0x99; 16]);

        let SyscallOutcome::Return(shared) =
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, PAGE)
        else {
            panic!("shared file mmap");
        };
        assert!(env.read(shared, 16).iter().all(|&b| b == 0x22));
        env.write(shared, &[0x55; 16]);

        let buf = env.alloc(16);
        env.ok("pread64", &[fd, buf, 16, 0]);
        assert!(
            env.read(buf, 16).iter().all(|&b| b == 0x11),
            "private write stays private"
        );
        env.ok("pread64", &[fd, buf, 16, PAGE]);
        assert!(
            env.read(buf, 16).iter().all(|&b| b == 0x55),
            "shared write reaches the file"
        );

        // Shared writable mapping of an O_RDONLY descriptor is EACCES; private is fine.
        let ro = env.open("/img/base.bin", O_RDONLY, 0);
        assert!(matches!(
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0),
            SyscallOutcome::Error(Errno::EACCES)
        ));
        let SyscallOutcome::Return(ro_shared) = mmap(env, PAGE, PROT_READ, MAP_SHARED, ro, 0)
        else {
            panic!("read-only shared mmap");
        };
        assert_eq!(
            env.err("mprotect", &[ro_shared, PAGE, PROT_READ | PROT_WRITE]),
            Errno::EACCES
        );
        let SyscallOutcome::Return(ro_private) = mmap(env, PAGE, PROT_READ, MAP_PRIVATE, ro, 0)
        else {
            panic!("read-only private mmap");
        };
        env.ok("mprotect", &[ro_private, PAGE, PROT_READ | PROT_WRITE]);
        assert!(matches!(
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, ro, 0),
            SyscallOutcome::Return(_)
        ));
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, MAP_PRIVATE, fd, 1),
            SyscallOutcome::Error(Errno::EINVAL)
        ));
    });
}

#[test]
fn mmap_tmpfs_file_private_shared_devzero_and_errnos() {
    each_arch(|env| {
        let mut content = vec![0u8; PAGE as usize + 10];
        content[..5].copy_from_slice(b"hello");
        content[PAGE as usize..].copy_from_slice(b"second-pg!");
        env.create("/tmp/mapme", &content);
        let fd = env.open("/tmp/mapme", O_RDONLY, 0);
        let SyscallOutcome::Return(va) = mmap(env, 2 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0) else {
            panic!("tmpfs private mmap");
        };
        assert_eq!(env.read(va, 5), b"hello");
        assert_eq!(env.read(va + PAGE, 10), b"second-pg!");
        assert!(env.read(va + PAGE + 10, 16).iter().all(|&b| b == 0));
        assert!(
            env.mm.copy_out(env.as_handle, va, b"x").is_err(),
            "PROT_READ is enforced"
        );
        let SyscallOutcome::Return(off_va) = mmap(env, PAGE, PROT_READ, MAP_PRIVATE, fd, PAGE)
        else {
            panic!("offset mmap");
        };
        assert_eq!(env.read(off_va, 10), b"second-pg!");
        // gVisor `MMapFileTest.Map*Page`: the end must fit in `MAX_LFS_FILESIZE`.
        let last = i64::MAX as u64 & !(PAGE - 1);
        for off in [last, i64::MIN as u64, -(2 * PAGE as i64) as u64] {
            assert_eq!(
                mmap(env, PAGE, PROT_READ, MAP_PRIVATE, fd, off),
                SyscallOutcome::Error(Errno(75)),
                "offset {off:#x}"
            );
        }
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, MAP_PRIVATE, fd, last - PAGE),
            SyscallOutcome::Return(_)
        ));
        // Linux `do_mmap`: `MAP_SHARED_VALIDATE` (0x03) refuses flags it does not know.
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, 0x03 | 0x2000, fd, 0),
            SyscallOutcome::Return(_)
        ));
        for flags in [0x03 | 0x8_0000, 0x03 | 0x80] {
            assert_eq!(
                mmap(env, PAGE, PROT_READ, flags, fd, 0),
                SyscallOutcome::Error(Errno::EOPNOTSUPP),
                "flags {flags:#x}"
            );
        }
        let SyscallOutcome::Return(ro_shared) = mmap(env, PAGE, PROT_READ, MAP_SHARED, fd, 0)
        else {
            panic!("read-only MAP_SHARED of an O_RDONLY tmpfs fd");
        };
        assert_eq!(env.read(ro_shared, 5), b"hello");
        assert!(matches!(
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0),
            SyscallOutcome::Error(Errno::EACCES)
        ));
        assert_eq!(
            env.err("mprotect", &[ro_shared, PAGE, PROT_READ | PROT_WRITE]),
            Errno::EACCES,
            "no write upgrade on a read-only shared map"
        );
        let rw = env.open("/tmp/mapme", O_RDWR, 0);
        assert!(matches!(
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, rw, 0),
            SyscallOutcome::Return(_)
        ));

        let zero = env.open("/dev/zero", O_RDWR, 0);
        let SyscallOutcome::Return(z) =
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, zero, 0)
        else {
            panic!("/dev/zero mmap");
        };
        assert!(env.read(z, 64).iter().all(|&b| b == 0));

        let wo = env.open("/tmp/mapme", O_WRONLY, 0);
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, MAP_PRIVATE, wo, 0),
            SyscallOutcome::Error(Errno::EACCES)
        ));
        let dir = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, MAP_PRIVATE, dir, 0),
            SyscallOutcome::Error(Errno::ENODEV)
        ));
        let fds = env.alloc(8);
        env.ok("pipe2", &[fds, 0]);
        let r = u64::from(env.u32_at(fds));
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, MAP_PRIVATE, r, 0),
            SyscallOutcome::Error(Errno::ENODEV)
        ));
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, MAP_PRIVATE, 999, 0),
            SyscallOutcome::Error(Errno::EBADF)
        ));
        assert!(matches!(
            mmap(env, PAGE, PROT_READ, MAP_SHARED | MAP_PRIVATE | 4, fd, 0),
            SyscallOutcome::Error(Errno::EINVAL)
        ));
    });
}

/// Linux `generic_copy_file_checks`: file kinds before access modes, the count
/// shortened to the input's EOF before the same-file overlap check.
#[test]
fn copy_file_range_clamps_to_eof_before_the_overlap_check() {
    each_arch(|env| {
        env.create("/tmp/c", &[7u8; 100]);
        let fd = env.open("/tmp/c", O_RDWR, 0);
        let (pin, pout) = (env.put(&0u64.to_le_bytes()), env.put(&200u64.to_le_bytes()));
        assert_eq!(
            env.ok("copy_file_range", &[fd, pin, fd, pout, 1 << 40, 0]),
            100
        );
        let off = |env: &Env, p: u64| u64::from_le_bytes(env.read(p, 8).try_into().unwrap());
        assert_eq!((off(env, pin), off(env, pout)), (100, 300));
        assert_eq!(env.ok("lseek", &[fd, 0, SEEK_END]), 300);

        env.write(pin, &0u64.to_le_bytes());
        env.write(pout, &50u64.to_le_bytes());
        assert_eq!(
            env.err("copy_file_range", &[fd, pin, fd, pout, 100, 0]),
            Errno::EINVAL
        );
        env.write(pin, &400u64.to_le_bytes());
        assert_eq!(env.ok("copy_file_range", &[fd, pin, fd, pout, 100, 0]), 0);

        let dir = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        let ro = env.open("/tmp/c", O_RDONLY, 0);
        assert_eq!(
            env.err("copy_file_range", &[dir, 0, ro, 0, 1, 0]),
            Errno::EISDIR
        );
        assert_eq!(
            env.err("copy_file_range", &[ro, 0, ro, 0, 1, 0]),
            Errno::EBADF
        );
        let app = env.open("/tmp/c", O_WRONLY | O_APPEND, 0);
        assert_eq!(
            env.err("copy_file_range", &[fd, 0, app, 0, 1, 0]),
            Errno::EBADF
        );
        assert_eq!(
            env.err("copy_file_range", &[fd, 0, fd, 0, 1, 1]),
            Errno::EINVAL
        );
    });
}

/// No filesystem stores extended attributes: names in known namespaces read
/// (and remove) as absent, lists are empty, set is refused, the target must
/// still resolve, and names and flags are checked as on Linux tmpfs.
#[test]
fn xattr_calls_report_no_attributes() {
    const ENODATA: Errno = Errno(61);
    each_arch(|env| {
        env.create("/tmp/x", b"x");
        let (path, name, buf) = (env.cstr("/tmp/x"), env.cstr("user.a"), env.alloc(64));
        let fd = env.open("/tmp/x", O_RDONLY, 0);
        for get in ["getxattr", "lgetxattr"] {
            assert_eq!(env.err(get, &[path, name, buf, 64]), ENODATA);
        }
        assert_eq!(env.err("fgetxattr", &[fd, name, buf, 64]), ENODATA);
        for list in ["listxattr", "llistxattr"] {
            assert_eq!(env.ok(list, &[path, buf, 64]), 0);
        }
        assert_eq!(env.ok("flistxattr", &[fd, buf, 64]), 0);
        for change in ["setxattr", "lsetxattr"] {
            assert_eq!(env.err(change, &[path, name, buf, 1, 0]), Errno::EOPNOTSUPP);
        }
        assert_eq!(
            env.err("fsetxattr", &[fd, name, buf, 1, 0]),
            Errno::EOPNOTSUPP
        );
        assert_eq!(env.err("removexattr", &[path, name]), ENODATA);
        assert_eq!(env.err("fremovexattr", &[fd, name]), ENODATA);
        let (empty, long) = (env.cstr(""), env.cstr(&"u".repeat(256)));
        let (bogus, bare) = (env.cstr("bogus.a"), env.cstr("user."));
        let acl = env.cstr("system.posix_acl_access");
        assert_eq!(env.err("getxattr", &[path, empty, buf, 64]), Errno::ERANGE);
        assert_eq!(env.err("getxattr", &[path, long, buf, 64]), Errno::ERANGE);
        assert_eq!(
            env.err("getxattr", &[path, bogus, buf, 64]),
            Errno::EOPNOTSUPP
        );
        assert_eq!(env.err("getxattr", &[path, bare, buf, 64]), Errno::EINVAL);
        assert_eq!(env.err("getxattr", &[path, acl, buf, 64]), ENODATA);
        assert_eq!(env.err("getxattr", &[path, BAD, buf, 64]), Errno::EFAULT);
        assert_eq!(env.err("setxattr", &[path, name, buf, 1, 4]), Errno::EINVAL);
        assert_eq!(
            env.err("setxattr", &[path, empty, buf, 1, 0]),
            Errno::ERANGE
        );
        assert_eq!(
            env.err("setxattr", &[path, name, buf, 65_537, 0]),
            Errno::E2BIG
        );
        assert_eq!(env.err("removexattr", &[path, bogus]), Errno::EOPNOTSUPP);
        let missing = env.cstr("/tmp/none");
        assert_eq!(
            env.err("getxattr", &[missing, name, buf, 64]),
            Errno::ENOENT
        );
        assert_eq!(env.err("fgetxattr", &[999, name, buf, 64]), Errno::EBADF);
    });
}

// ============================================================================
// select and pselect6
// ============================================================================

fn fd_set(env: &Env, fds: &[u64]) -> u64 {
    env.put(&fds.iter().fold(0u64, |m, fd| m | 1 << fd).to_le_bytes())
}

fn fd_bits(env: &Env, set: u64) -> u64 {
    u64::from_le_bytes(env.read(set, 8).try_into().unwrap())
}

fn timeout(env: &Env, sec: i64, frac: i64) -> u64 {
    env.put(&[sec.to_le_bytes(), frac.to_le_bytes()].concat())
}

fn time_left(env: &Env, ptr: u64) -> (i64, i64) {
    let raw = env.read(ptr, 16);
    let word = |i: usize| i64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
    (word(0), word(1))
}

/// Linux `select`/`pselect6`: sets are rewritten with only the ready bits, the
/// count is the number of bits set, the time left is written back, a zero
/// timeout polls, and bad sets, counts, timeouts and masks fail.
fn check_select(env: &mut Env, name: &str, per_sec: i64, sig: impl Fn(&Env) -> u64) {
    let fds = env.alloc(8);
    env.ok("pipe2", &[fds, 0]);
    let r = u64::from(env.u32_at(fds));
    let w = u64::from(env.u32_at(fds + 4));
    let nfds = w.max(r) + 1;

    let (rs, ws) = (fd_set(env, &[r]), fd_set(env, &[r, w]));
    let tmo = timeout(env, 5, 0);
    let sigarg = sig(env);
    assert_eq!(env.ok(name, &[nfds, rs, ws, 0, tmo, sigarg]), 1);
    assert_eq!((fd_bits(env, rs), fd_bits(env, ws)), (0, 1 << w));
    let (sec, frac) = time_left(env, tmo);
    assert!(
        (4..=5).contains(&sec) && (0..per_sec).contains(&frac),
        "{sec}.{frac}"
    );

    env.write_fd(w, b"x");
    let (rs, ws) = (fd_set(env, &[r]), fd_set(env, &[w]));
    assert_eq!(env.ok(name, &[nfds, rs, ws, 0, 0, sigarg]), 2);
    assert_eq!((fd_bits(env, rs), fd_bits(env, ws)), (1 << r, 1 << w));
    env.read_fd(r, 1);

    let rs = fd_set(env, &[r]);
    let zero = timeout(env, 0, 0);
    assert_eq!(env.ok(name, &[nfds, rs, 0, 0, zero, sigarg]), 0);
    assert_eq!(fd_bits(env, rs), 0);
    let short = timeout(env, 0, per_sec / 100);
    assert_eq!(
        env.ok(name, &[nfds, fd_set(env, &[r]), 0, 0, short, sigarg]),
        0
    );
    assert_eq!(time_left(env, short), (0, 0));
    assert_eq!(env.ok(name, &[0, 0, 0, 0, zero, sigarg]), 0);

    let bad_fd = fd_set(env, &[40]);
    assert_eq!(
        env.err(name, &[41, bad_fd, 0, 0, zero, sigarg]),
        Errno::EBADF
    );
    assert_eq!(
        env.err(name, &[u64::MAX, 0, 0, 0, zero, sigarg]),
        Errno::EINVAL
    );
    let neg = timeout(env, -1, 0);
    assert_eq!(env.err(name, &[nfds, rs, 0, 0, neg, sigarg]), Errno::EINVAL);
    let neg_frac = timeout(env, 0, -1);
    assert_eq!(
        env.err(name, &[nfds, rs, 0, 0, neg_frac, sigarg]),
        Errno::EINVAL
    );
    assert_eq!(
        env.ok(name, &[1 << 32, 0, 0, 0, zero, sigarg]),
        0,
        "nfds is an int"
    );
    // `pselect6` refuses tv_nsec >= 1e9; `select` folds whole seconds out of tv_usec.
    let over = timeout(env, 0, per_sec + per_sec / 50);
    if name == "pselect6" {
        assert_eq!(
            env.err(name, &[nfds, rs, 0, 0, over, sigarg]),
            Errno::EINVAL
        );
    } else {
        let started = std::time::Instant::now();
        assert_eq!(env.ok(name, &[0, 0, 0, 0, over, sigarg]), 0);
        assert!(started.elapsed() >= std::time::Duration::from_millis(1020));
        assert_eq!(time_left(env, over), (0, 0));
    }
    assert_eq!(
        env.err(name, &[nfds, BAD, 0, 0, zero, sigarg]),
        Errno::EFAULT
    );
}

#[test]
fn pselect6_and_select_wait_on_fd_sets() {
    each_arch(|env| {
        let mask = env.put(&0u64.to_le_bytes());
        check_select(env, "pselect6", 1_000_000_000, |env| {
            env.put(&[mask.to_le_bytes(), 8u64.to_le_bytes()].concat())
        });
        let bad_len = env.put(&[mask.to_le_bytes(), 7u64.to_le_bytes()].concat());
        let zero = timeout(env, 0, 0);
        assert_eq!(
            env.err("pselect6", &[0, 0, 0, 0, zero, bad_len]),
            Errno::EINVAL
        );
        let no_mask = env.put(&[0u64.to_le_bytes(), 7u64.to_le_bytes()].concat());
        assert_eq!(env.ok("pselect6", &[0, 0, 0, 0, zero, no_mask]), 0);
        if env.arch == ArchKind::X86_64 {
            check_select(env, "select", 1_000_000, |_| 0);
        }
    });
}

/// `ld.so` reserves a library with `MAP_DENYWRITE` (arm64 Ubuntu's 64 KiB `p_align`);
/// Linux ignores it and the other legacy hint flags on anonymous mappings too.
#[test]
fn mmap_anonymous_ignores_denywrite_and_hint_flags() {
    const MAP_DENYWRITE: u64 = 0x0800;
    const MAP_NORESERVE: u64 = 0x4000;
    const MAP_POPULATE: u64 = 0x8000;
    each_arch(|env| {
        let reserve = MAP_PRIVATE | MAP_ANONYMOUS | MAP_DENYWRITE;
        let SyscallOutcome::Return(va) = mmap(env, 4 * PAGE, 0, reserve, u64::MAX, 0) else {
            panic!("PROT_NONE MAP_DENYWRITE reservation");
        };
        assert!(env.mm.copy_out(env.as_handle, va, b"x").is_err());
        let hints = MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE | MAP_POPULATE;
        let SyscallOutcome::Return(rw) =
            mmap(env, PAGE, PROT_READ | PROT_WRITE, hints, u64::MAX, 0)
        else {
            panic!("MAP_NORESERVE | MAP_POPULATE anonymous mapping");
        };
        env.mm.copy_out(env.as_handle, rw, b"ok").unwrap();
        assert_eq!(env.read(rw, 2), b"ok");
    });
}

#[test]
fn madvise_dontneed_semantics_and_advice_validation() {
    each_arch(|env| {
        // Anonymous private: DONTNEED zero-fills on next touch.
        let SyscallOutcome::Return(anon) = mmap(
            env,
            2 * PAGE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1i64 as u64,
            0,
        ) else {
            panic!("anon mmap");
        };
        env.write(anon, &[0x77; 32]);
        env.write(anon + PAGE, &[0x78; 32]);
        assert_eq!(env.ok("madvise", &[anon, PAGE, 4]), 0);
        assert!(env.read(anon, 32).iter().all(|&b| b == 0));
        assert!(
            env.read(anon + PAGE, 32).iter().all(|&b| b == 0x78),
            "outside range untouched"
        );
        env.write(anon + PAGE, &[0x79; 32]);
        assert_eq!(env.ok("madvise", &[anon, 2 * PAGE, 8]), 0);
        assert!(
            env.read(anon + PAGE, 32).iter().all(|&b| b == 0),
            "MADV_FREE drops too"
        );

        // Private file mapping: DONTNEED discards the CoW copy and re-reads the file.
        let fd = env.open("/img/base.bin", O_RDWR, 0);
        let SyscallOutcome::Return(private) =
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0)
        else {
            panic!("private mmap");
        };
        env.write(private, &[0x99; 16]);
        assert_eq!(env.err("madvise", &[private, PAGE, 8]), Errno::EINVAL);
        assert!(
            env.read(private, 16).iter().all(|&b| b == 0x99),
            "MADV_FREE on a file mapping keeps the data"
        );
        env.ok("madvise", &[private, PAGE, 4]);
        assert!(env.read(private, 16).iter().all(|&b| b == 0x11));

        // Shared file mapping: data survives DONTNEED.
        let SyscallOutcome::Return(shared) =
            mmap(env, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 2 * PAGE)
        else {
            panic!("shared mmap");
        };
        env.write(shared, &[0x44; 16]);
        env.ok("madvise", &[shared, PAGE, 4]);
        assert!(env.read(shared, 16).iter().all(|&b| b == 0x44));

        for hint in [0, 1, 2, 3, 10, 11, 12, 13, 14, 15, 16, 17] {
            assert_eq!(env.ok("madvise", &[anon, PAGE, hint]), 0, "advice {hint}");
        }
        assert_eq!(env.ok("madvise", &[anon, 0, 4]), 0);
        assert_eq!(env.err("madvise", &[anon + 1, PAGE, 4]), Errno::EINVAL);
        assert_eq!(env.err("madvise", &[anon, PAGE, 9]), Errno::ENOSYS);
        assert_eq!(env.err("madvise", &[anon, PAGE, 100]), Errno::EPERM);
        assert_eq!(env.err("madvise", &[anon, PAGE, 999]), Errno::EINVAL);
        // A range covering an unmapped hole: ENOMEM.
        env.mm
            .munmap(&env.thread, env.as_handle, anon + PAGE, PAGE)
            .unwrap();
        assert_eq!(env.err("madvise", &[anon, 2 * PAGE, 4]), Errno::ENOMEM);
        for hint in [0, 3, 10] {
            assert_eq!(
                env.err("madvise", &[anon, 2 * PAGE, hint]),
                Errno::ENOMEM,
                "advice {hint} over a hole"
            );
        }
        assert_eq!(env.err("madvise", &[anon, -1i64 as u64, 0]), Errno::EINVAL);
    });
}

fn map_fd(env: &mut Env, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> u64 {
    match mmap(env, len, prot, flags, fd, off) {
        SyscallOutcome::Return(va) => va,
        other => panic!("{:?} mmap: {other:?}", env.arch),
    }
}

fn pread_at(env: &mut Env, fd: u64, off: u64, len: usize) -> Vec<u8> {
    let buf = env.alloc(len as u64);
    let n = env.ok("pread64", &[fd, buf, len as u64, off]) as usize;
    env.read(buf, n)
}

fn pwrite_at(env: &mut Env, fd: u64, off: u64, data: &[u8]) {
    let buf = env.put(data);
    assert_eq!(
        env.ok("pwrite64", &[fd, buf, data.len() as u64, off]),
        data.len() as u64
    );
}

fn fault(env: &Env, as_h: Handle<AddressSpace>, va: u64, access: Access) -> Result<(), FaultError> {
    env.mm.handle_fault(as_h, va, access).map(|_| ())
}

#[test]
fn tmpfs_map_shared_writes_reach_read_other_mappers_and_forked_child() {
    each_arch(|env| {
        for path in ["/tmp/shared", "/rootfile"] {
            env.create(path, &[0x11; 2 * PAGE as usize]);
            let fd = env.open(path, O_RDWR, 0);
            let a = map_fd(env, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
            let b = map_fd(env, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, PAGE);

            env.write(a + PAGE + 8, b"via-map");
            assert_eq!(
                pread_at(env, fd, PAGE + 8, 7),
                b"via-map",
                "{path}: read sees store"
            );
            assert_eq!(
                env.read(b + 8, 7),
                b"via-map",
                "{path}: second mapper sees store"
            );

            pwrite_at(env, fd, 16, b"via-pwrite");
            assert_eq!(
                env.read(a + 16, 10),
                b"via-pwrite",
                "{path}: map sees pwrite"
            );

            let child = env.mm.fork_cow(&env.thread, env.as_handle).unwrap();
            let mut got = [0u8; 10];
            env.mm.copy_in(child, a + 16, &mut got).unwrap();
            assert_eq!(&got, b"via-pwrite", "{path}: child inherits the shared map");
            env.mm.copy_out(child, b + 32, b"from-child").unwrap();
            assert_eq!(
                env.read(a + PAGE + 32, 10),
                b"from-child",
                "{path}: parent sees child"
            );
            assert_eq!(pread_at(env, fd, PAGE + 32, 10), b"from-child");
            env.write(a + 48, b"from-parent");
            env.mm.copy_in(child, a + 48, &mut got).unwrap();
            assert_eq!(&got[..], &b"from-parent"[..10]);
            env.mm.destroy_address_space(&env.thread, child).unwrap();

            env.ok("munmap", &[a, 2 * PAGE]);
            env.ok("munmap", &[b, PAGE]);
            env.ok("close", &[fd]);
            let p = env.cstr(path);
            env.ok("unlinkat", &[AT_FDCWD, p, 0]);
        }
    });
}

#[test]
fn tmpfs_map_private_is_cow_and_clean_pages_track_the_file() {
    each_arch(|env| {
        env.create("/tmp/private", &[0x5a; 2 * PAGE as usize]);
        let fd = env.open("/tmp/private", O_RDWR, 0);
        let va = map_fd(env, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
        assert!(env.read(va, 16).iter().all(|&b| b == 0x5a));
        assert!(env.read(va + PAGE, 16).iter().all(|&b| b == 0x5a));

        pwrite_at(env, fd, 0, b"file-write");
        assert_eq!(
            env.read(va, 10),
            b"file-write",
            "clean private page tracks the file"
        );

        env.write(va + PAGE, b"private");
        assert!(
            pread_at(env, fd, PAGE, 7).iter().all(|&b| b == 0x5a),
            "private stores stay private"
        );
        pwrite_at(env, fd, PAGE, b"LATER!!");
        assert_eq!(
            env.read(va + PAGE, 7),
            b"private",
            "a CoW-broken page keeps its copy"
        );

        env.ok("madvise", &[va + PAGE, PAGE, 4]);
        assert_eq!(
            env.read(va + PAGE, 7),
            b"LATER!!",
            "MADV_DONTNEED re-reads the file"
        );
        assert_eq!(env.err("madvise", &[va, PAGE, 8]), Errno::EINVAL);

        env.ok("mprotect", &[va, PAGE, PROT_READ]);
        assert!(env.mm.copy_out(env.as_handle, va, b"x").is_err());
    });
}

#[test]
fn tmpfs_sigbus_past_eof_and_truncate_invalidates_every_mapper() {
    each_arch(|env| {
        env.create("/tmp/trunc", &[0x33; 3 * PAGE as usize]);
        let fd = env.open("/tmp/trunc", O_RDWR, 0);
        let shared = map_fd(env, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        let private = map_fd(env, 3 * PAGE, PROT_READ, MAP_PRIVATE, fd, 0);
        assert!(
            matches!(
                fault(env, env.as_handle, shared + 3 * PAGE, Access::READ),
                Err(FaultError::SigBus { .. })
            ),
            "a page wholly past EOF is SIGBUS"
        );

        let child = env.mm.fork_cow(&env.thread, env.as_handle).unwrap();
        for as_h in [env.as_handle, child] {
            for va in [shared + 2 * PAGE, private + 2 * PAGE] {
                fault(env, as_h, va, Access::READ).unwrap();
                assert!(env.mm.backing_slice_for_page(as_h, va).unwrap().is_some());
            }
        }

        env.ok("ftruncate", &[fd, PAGE + 100]);
        for as_h in [env.as_handle, child] {
            for va in [shared + 2 * PAGE, private + 2 * PAGE] {
                assert_eq!(
                    env.mm.backing_slice_for_page(as_h, va).unwrap(),
                    None,
                    "truncate unmapped {va:#x} before returning"
                );
                assert!(matches!(
                    fault(env, as_h, va, Access::READ),
                    Err(FaultError::SigBus { .. })
                ));
            }
            let mut tail = [0xffu8; 16];
            env.mm
                .copy_in(as_h, shared + PAGE + 100, &mut tail)
                .unwrap();
            assert_eq!(
                tail, [0; 16],
                "the partial EOF page is zeroed past the new size"
            );
        }
        env.mm.destroy_address_space(&env.thread, child).unwrap();

        env.ok("ftruncate", &[fd, 3 * PAGE]);
        assert!(
            env.read(shared + 2 * PAGE, 16).iter().all(|&b| b == 0),
            "regrown page is zero"
        );
    });
}

#[test]
fn tmpfs_empty_write_past_eof_changes_neither_size_nor_quota() {
    each_arch(|env| {
        for (path, paged) in [("/tmp/inline", false), ("/tmp/paged", true)] {
            env.create(path, b"abc");
            let fd = env.open(path, O_RDWR, 0);
            if paged {
                env.vfs
                    .file_content_for_fd(&env.thread, &env.fds, fd as u32)
                    .unwrap()
                    .expect("tmpfs file has a FileContent");
            }
            let used = env.tmp.used_bytes();
            let buf = env.alloc(1);
            assert_eq!(env.ok("pwrite64", &[fd, buf, 0, 3 * PAGE]), 0);
            assert_eq!(env.stat_path(path, 0).1, 3, "{path}: size unchanged");
            assert_eq!(env.tmp.used_bytes(), used, "{path}: quota unchanged");
            env.ok("close", &[fd]);
        }
    });
}

#[test]
fn tmpfs_unlinked_mapped_file_lives_until_munmap_and_release_frees_every_frame() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        env.create("/tmp/gone", &[0x77; 4 * PAGE as usize]);
        let fd = env.open("/tmp/gone", O_RDWR, 0);
        let fc = env
            .vfs
            .file_content_for_fd(&env.thread, &env.fds, fd as u32)
            .unwrap()
            .expect("tmpfs file has a FileContent");
        let va = map_fd(
            &mut env,
            4 * PAGE,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        );
        let child = env.mm.fork_cow(&env.thread, env.as_handle).unwrap();
        env.ok("close", &[fd]);
        let p = env.cstr("/tmp/gone");
        env.ok("unlinkat", &[AT_FDCWD, p, 0]);

        env.write(va + 3 * PAGE, b"still here");
        let mut got = [0u8; 10];
        env.mm.copy_in(child, va + 3 * PAGE, &mut got).unwrap();
        assert_eq!(
            &got, b"still here",
            "{arch:?}: mapping outlives the name and fd"
        );
        env.mm.destroy_address_space(&env.thread, child).unwrap();
        assert_eq!(env.mm.file_content_size(fc).unwrap(), 4 * PAGE);
        env.ok("munmap", &[va, 4 * PAGE]);
        assert!(
            env.mm.file_content_size(fc).is_err(),
            "{arch:?}: last munmap destroys the orphaned file"
        );

        env.create("/tmp/kept", &[0x12; PAGE as usize]);
        env.create("/rootfile", &[0x13; PAGE as usize]);
        let fd = env.open("/tmp/kept", O_RDWR, 0);
        let kept = env
            .vfs
            .file_content_for_fd(&env.thread, &env.fds, fd as u32)
            .unwrap()
            .unwrap();
        let rfd = env.open("/rootfile", O_RDONLY, 0);
        let rootfile = env
            .vfs
            .file_content_for_fd(&env.thread, &env.fds, rfd as u32)
            .unwrap()
            .unwrap();
        let kept_va = map_fd(&mut env, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        env.vfs.release_file_contents(&env.thread);
        assert!(
            env.mm.file_content_size(rootfile).is_err(),
            "{arch:?}: unmapped freed"
        );
        assert_eq!(
            env.read(kept_va, 4),
            [0x12; 4],
            "{arch:?}: mapped one lives on"
        );
        env.ok("munmap", &[kept_va, PAGE]);
        assert!(env.mm.file_content_size(kept).is_err());
        let pool = Arc::clone(env.mm.pool());
        env.teardown();
        assert_eq!(
            pool.live_frames(),
            0,
            "{arch:?}: teardown frees every frame"
        );
    }
}

#[test]
fn open_excl_and_creat_paths_still_work_with_dirfd() {
    each_arch(|env| {
        let dirfd = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        let n = env.cstr("excl");
        env.ok("openat", &[dirfd, n, O_CREAT | O_EXCL | O_WRONLY, 0o600]);
        assert_eq!(
            env.err("openat", &[dirfd, n, O_CREAT | O_EXCL | O_WRONLY, 0o600]),
            Errno::EEXIST
        );
        assert_eq!(env.stat_path("/tmp/excl", 0).0, S_IFREG | 0o600);
    });
}

// ============================================================================
// gVisor conformance: FIFOs, SIGPIPE, pipe ESPIPE, directory errnos, statx mount
// root, RENAME_EXCHANGE (expectations from gVisor's `pipe`, `mknod`, `open`,
// `unlink`, `stat` and `rename` syscall tests, which match Linux).
// ============================================================================

const O_TRUNC: u64 = 0o1000;
const S_IFCHR: u32 = 0o020000;
const S_IFBLK: u32 = 0o060000;
const S_IFSOCK: u32 = 0o140000;
const F_GETFL: u64 = 3;
const F_GETPIPE_SZ: u64 = 1032;
const RENAME_NOREPLACE: u64 = 1;
const RENAME_EXCHANGE: u64 = 2;
const SIGPIPE: i32 = 13;

impl Env {
    fn arch_flag(&self, arm64: u32, x86_64: u32) -> u64 {
        u64::from(match self.arch {
            ArchKind::Arm64 => arm64,
            ArchKind::X86_64 => x86_64,
        })
    }

    fn o_largefile(&self) -> u64 {
        self.arch_flag(
            rvisor_kernel_abi::arm64::O_LARGEFILE,
            rvisor_kernel_abi::x86_64::O_LARGEFILE,
        )
    }

    fn o_nofollow(&self) -> u64 {
        self.arch_flag(
            rvisor_kernel_abi::arm64::O_NOFOLLOW,
            rvisor_kernel_abi::x86_64::O_NOFOLLOW,
        )
    }

    fn o_direct(&self) -> u64 {
        self.arch_flag(
            rvisor_kernel_abi::arm64::O_DIRECT,
            rvisor_kernel_abi::x86_64::O_DIRECT,
        )
    }

    fn mknod(&mut self, path: &str, mode: u32, dev: u64) -> SyscallOutcome {
        let p = self.cstr(path);
        self.call("mknodat", &[AT_FDCWD, p, u64::from(mode), dev])
    }

    fn open_err(&mut self, path: &str, flags: u64) -> Errno {
        let p = self.cstr(path);
        self.err("openat", &[AT_FDCWD, p, flags, 0o644])
    }

    /// `(stx_mask, stx_attributes, stx_attributes_mask, stx_mnt_id, rdev major, rdev minor)`.
    fn statx_mount(
        &mut self,
        dirfd: u64,
        path: &str,
        flags: u64,
    ) -> (u32, u64, u64, u64, u32, u32) {
        let p = self.cstr(path);
        let buf = self.alloc(256);
        self.ok("statx", &[dirfd, p, flags, 0x7ff, buf]);
        (
            self.u32_at(buf),
            self.u64_at(buf + 8),
            self.u64_at(buf + 56),
            self.u64_at(buf + 144),
            self.u32_at(buf + 128),
            self.u32_at(buf + 132),
        )
    }

    fn take_signal(&self) -> Option<i32> {
        self.tasks
            .dequeue_deliverable_signal(self.owner.as_ref().unwrap(), &self.thread)
            .map(|s| s.signo)
    }

    fn peer_parts(&self) -> PeerParts {
        PeerParts {
            arch: self.arch,
            quiescence: Arc::clone(&self._quiescence),
            tasks: Arc::clone(&self.tasks),
            mm: Arc::clone(&self.mm),
            vfs: Arc::clone(&self.vfs),
            fds: Arc::clone(&self.fds),
            fs_ctx: self.fs_ctx,
            as_handle: self.as_handle,
        }
    }
}

/// What a second task of `Env`'s sandbox shares with it.
struct PeerParts {
    arch: ArchKind,
    quiescence: Arc<QuiescenceDomain>,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    fds: Arc<FdTable>,
    fs_ctx: Handle<FsContext>,
    as_handle: Handle<AddressSpace>,
}

/// A second task, same fd table and address space, issuing syscalls on its own host thread.
struct Peer {
    p: PeerParts,
    thread: RegisteredThread,
    task: Handle<Task>,
    thread_group: Handle<ThreadGroup>,
    owner: Option<PrivateOwner<Task>>,
    deferred: DeferredList,
}

impl Peer {
    fn new(p: PeerParts) -> Self {
        let thread = p.quiescence.register();
        let SpawnedTask {
            task,
            thread_group,
            owner,
            ..
        } = p
            .tasks
            .spawn_init_process(
                &thread,
                TaskHandleSet {
                    address_space: p.as_handle,
                    ..TaskHandleSet::default()
                },
            )
            .unwrap();
        Self {
            p,
            thread,
            task,
            thread_group,
            owner: Some(owner),
            deferred: DeferredList::new(),
        }
    }

    fn call(&mut self, name: &str, a: &[u64]) -> SyscallOutcome {
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap();
        let nr = match self.p.arch {
            ArchKind::Arm64 => spec.nr_arm64,
            ArchKind::X86_64 => spec.nr_x86_64,
        }
        .unwrap();
        let mut args = [0u64; 6];
        args[..a.len()].copy_from_slice(a);
        let mut ctx = SyscallCtx {
            mm: &*self.p.mm,
            tasks: &self.p.tasks,
            owner: self.owner.as_mut().unwrap(),
            thread_group: self.thread_group,
            address_space: self.p.as_handle,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr as u64,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: Some(&self.p.vfs),
            fd_table: Some(&self.p.fds),
            fs_ctx: Some(self.p.fs_ctx),
            net: None,
            kernel: None,
        };
        let args = SyscallArgs { args };
        match self.p.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr, &mut ctx, &args),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr, &mut ctx, &args),
        }
    }

    fn sigpipe_pending(&self) -> bool {
        self.p
            .tasks
            .dequeue_deliverable_signal(self.owner.as_ref().unwrap(), &self.thread)
            .is_some_and(|s| s.signo == SIGPIPE)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            self.p.tasks.exit_task(owner, 0, &self.thread);
        }
        let _ = self
            .p
            .tasks
            .reap_thread_group(self.thread_group, &self.thread, &mut self.deferred);
        self.p
            .tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
    }
}

/// Run `f` as a [`Peer`] on a new host thread; returns once the peer task is created.
fn spawn_peer<T: Send + 'static>(
    env: &Env,
    f: impl FnOnce(&mut Peer) -> T + Send + 'static,
) -> (Handle<Task>, std::thread::JoinHandle<T>) {
    let parts = env.peer_parts();
    let (tx, rx) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        let mut peer = Peer::new(parts);
        tx.send(peer.task).unwrap();
        f(&mut peer)
    });
    (rx.recv().unwrap(), join)
}

/// Wait (bounded) until `task` sleeps in an interruptible wait.
fn wait_until_blocked(env: &Env, task: Handle<Task>) {
    for _ in 0..5_000 {
        if env.tasks.waiters().is_in_interruptible_wait(task) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("peer task never blocked");
}

#[track_caller]
fn ret(outcome: SyscallOutcome) -> u64 {
    match outcome {
        SyscallOutcome::Return(v) => v,
        other => panic!("expected success, got {other:?}"),
    }
}

#[test]
fn mknodat_creates_fifos_regular_files_and_device_nodes() {
    each_arch(|env| {
        ret(env.mknod("/tmp/fifo", S_IFIFO | 0o666, 0));
        assert_eq!(env.stat_path("/tmp/fifo", 0).0, S_IFIFO | 0o644);
        ret(env.mknod("/tmp/reg0", 0o777, 0));
        assert_eq!(env.stat_path("/tmp/reg0", 0).0, S_IFREG | 0o755);
        ret(env.mknod("/tmp/reg1", S_IFREG | 0o600, 0));
        assert_eq!(
            env.stat_path("/tmp/reg1", 0),
            (S_IFREG | 0o600, 0, 1, env.stat_path("/tmp/reg1", 0).3)
        );
        let fd = env.open("/tmp/reg1", O_RDWR, 0);
        assert_eq!(env.write_fd(fd, b"abc"), 3);
        env.ok("close", &[fd]);
        ret(env.mknod("/tmp/sock", S_IFSOCK | 0o600, 0));
        assert_eq!(env.stat_path("/tmp/sock", 0).0, S_IFSOCK | 0o600);

        // Root may create device nodes; /dev/null's number opens /dev/null.
        ret(env.mknod("/tmp/null", S_IFCHR | 0o666, (1 << 8) | 3));
        let (_, _, _, _, maj, min) = env.statx_mount(AT_FDCWD, "/tmp/null", 0);
        assert_eq!((maj, min), (1, 3));
        assert_eq!(env.stat_path("/tmp/null", 0).0, S_IFCHR | 0o644);
        let fd = env.open("/tmp/null", O_RDWR, 0);
        assert_eq!(env.write_fd(fd, b"gone"), 4);
        assert!(env.read_fd(fd, 8).is_empty());
        env.ok("close", &[fd]);
        // A device number nothing implements, and block devices, open as ENXIO.
        ret(env.mknod("/tmp/nodev", S_IFCHR | 0o666, 42 << 8));
        assert_eq!(env.open_err("/tmp/nodev", O_RDWR), Errno::ENXIO);
        ret(env.mknod("/tmp/blk", S_IFBLK | 0o600, 7 << 8));
        assert_eq!(env.stat_path("/tmp/blk", 0).0, S_IFBLK | 0o600);
        assert_eq!(env.open_err("/tmp/blk", O_RDONLY), Errno::ENXIO);
        assert_eq!(env.open_err("/tmp/sock", O_RDONLY), Errno::ENXIO);

        let p = env.cstr("/tmp/d");
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        let dirfd = env.open("/tmp/d", O_RDONLY | env.o_directory(), 0);
        let rel = env.cstr("relfifo");
        env.ok("mknodat", &[dirfd, rel, u64::from(S_IFIFO | 0o600), 0]);
        assert_eq!(env.stat_path("/tmp/d/relfifo", 0).0, S_IFIFO | 0o600);
        let empty = env.cstr("");
        assert_eq!(
            env.err("mknodat", &[dirfd, empty, u64::from(S_IFREG | 0o777), 0]),
            Errno::ENOENT
        );

        let sym_target = env.cstr("/tmp");
        let sym = env.cstr("/tmp/sym");
        env.ok("symlinkat", &[sym_target, AT_FDCWD, sym]);
        for path in ["/tmp/reg1", "/tmp/sym"] {
            for mode in [S_IFREG, S_IFIFO] {
                assert_eq!(
                    env.mknod(path, mode, 0),
                    SyscallOutcome::Error(Errno::EEXIST)
                );
            }
        }
        assert_eq!(
            env.mknod("/tmp/x", S_IFDIR | 0o755, 0),
            SyscallOutcome::Error(Errno::EPERM)
        );
        assert_eq!(
            env.mknod("/tmp/x", S_IFLNK | 0o777, 0),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        assert_eq!(
            env.mknod("/tmp/x/", S_IFIFO, 0),
            SyscallOutcome::Error(Errno::ENOENT)
        );
        assert_eq!(
            env.mknod("/tmp/reg1/", S_IFIFO, 0),
            SyscallOutcome::Error(Errno::EEXIST)
        );

        if env.arch == ArchKind::X86_64 {
            let p = env.cstr("/tmp/legacy");
            env.ok("mknod", &[p, u64::from(S_IFIFO | 0o640), 0]);
            assert_eq!(env.stat_path("/tmp/legacy", 0).0, S_IFIFO | 0o640);
        }
        env.ok("close", &[dirfd]);
    });
}

#[test]
fn fifo_nonblocking_opens_io_and_errnos() {
    each_arch(|env| {
        ret(env.mknod("/tmp/fifo", S_IFIFO | 0o644, 0));
        let ino = env.stat_path("/tmp/fifo", 0).3;
        // No reader: a non-blocking write open is ENXIO; a non-blocking read open is fine.
        assert_eq!(
            env.open_err("/tmp/fifo", O_WRONLY | O_NONBLOCK),
            Errno::ENXIO
        );
        let r = env.open("/tmp/fifo", O_RDONLY | O_NONBLOCK, 0);
        // No writer has ever opened it: EOF, not EAGAIN, and no POLLHUP until one has come
        // and gone.
        assert!(env.read_fd(r, 4).is_empty());
        let hup = |env: &Env, fd: u64| {
            env.vfs
                .poll_readiness(&env.thread, &env.fds, fd as u32)
                .unwrap()
                .contains(rvisor_kernel_fs::PollEvents::HUP)
        };
        assert!(!hup(env, r));
        let w = env.open("/tmp/fifo", O_WRONLY | O_NONBLOCK, 0);
        env.ok("close", &[w]);
        assert!(hup(env, r));
        let w = env.open("/tmp/fifo", O_WRONLY | O_NONBLOCK, 0);
        assert!(!hup(env, r));
        let buf = env.alloc(8);
        assert_eq!(env.err("read", &[r, buf, 4]), Errno::EAGAIN);
        assert_eq!(env.write_fd(w, b"ping"), 4);
        assert_eq!(env.read_fd(r, 8), b"ping");

        let lf = env.o_largefile();
        assert_eq!(env.ok("fcntl", &[r, F_GETFL]), lf | O_NONBLOCK);
        assert_eq!(env.ok("fcntl", &[w, F_GETFL]), lf | O_NONBLOCK | O_WRONLY);
        assert!(env.ok("fcntl", &[r, F_GETPIPE_SZ]) >= 4096);
        let size = env.stat_size() as u64;
        for fd in [r, w] {
            let st = env.alloc(size);
            env.ok("fstat", &[fd, st]);
            assert_eq!(env.stat_fields(st).0 & S_IFMT, S_IFIFO);
            assert_eq!(env.stat_fields(st).3, ino);
            assert_eq!(env.err("lseek", &[fd, 0, SEEK_SET]), Errno::ESPIPE);
        }
        assert_eq!(env.err("pread64", &[w, buf, 4, 0]), Errno::ESPIPE);
        assert_eq!(env.err("pwrite64", &[r, buf, 4, 0]), Errno::ESPIPE);
        assert_eq!(env.err("write", &[r, buf, 4]), Errno::EBADF);
        assert_eq!(env.err("read", &[w, buf, 4]), Errno::EBADF);

        // O_RDWR never waits and is both ends; O_TRUNC is ignored, truncation is EINVAL.
        let rw = env.open("/tmp/fifo", O_RDWR | O_NONBLOCK | O_TRUNC, 0);
        assert_eq!(env.write_fd(rw, b"xy"), 2);
        assert_eq!(env.read_fd(r, 8), b"xy");
        let p = env.cstr("/tmp/fifo");
        assert_eq!(env.err("truncate", &[p, 0]), Errno::EINVAL);
        assert_eq!(env.err("ftruncate", &[rw, 0]), Errno::EINVAL);

        // The last writer closing is EOF for the reader.
        env.ok("close", &[w]);
        env.ok("close", &[rw]);
        assert!(env.read_fd(r, 4).is_empty());
        // Once every end closes, the next opener gets a fresh, empty pipe.
        let rw = env.open("/tmp/fifo", O_RDWR | O_NONBLOCK, 0);
        assert_eq!(env.write_fd(rw, b"stale"), 5);
        env.ok("close", &[rw]);
        env.ok("close", &[r]);
        let rw = env.open("/tmp/fifo", O_RDWR | O_NONBLOCK, 0);
        assert_eq!(env.err("read", &[rw, buf, 8]), Errno::EAGAIN);
        // A blocking read or write open does not wait while the other end is open.
        let r = env.open("/tmp/fifo", O_RDONLY, 0);
        let w = env.open("/tmp/fifo", O_WRONLY, 0);
        assert_eq!(env.ok("fcntl", &[r, F_GETFL]), lf);
        for fd in [r, w, rw] {
            env.ok("close", &[fd]);
        }
        assert_eq!(env.vfs.pipe_store().active_count(), 0);
    });
}

#[test]
fn fifo_blocking_open_waits_for_partner_and_restarts_without_side_effects() {
    each_arch(|env| {
        ret(env.mknod("/tmp/fifo", S_IFIFO | 0o644, 0));
        let path = env.cstr("/tmp/fifo");

        // A signal interrupts a partnerless blocking open (ERESTARTSYS) and undoes it:
        // there is no reader left behind, so a non-blocking writer still gets ENXIO.
        let me = env.owner.as_ref().unwrap().handle();
        env.tasks
            .queue_task_signal(
                me,
                10,
                rvisor_kernel_abi::signal::SigInfo::default(),
                &env.thread,
            )
            .unwrap();
        assert_eq!(
            env.call("openat", &[AT_FDCWD, path, O_RDONLY, 0]),
            SyscallOutcome::Restart(rvisor_kernel_sys::RestartKind::Sys)
        );
        assert_eq!(env.take_signal(), Some(10));
        assert_eq!(
            env.open_err("/tmp/fifo", O_WRONLY | O_NONBLOCK),
            Errno::ENXIO
        );
        assert_eq!(env.vfs.pipe_store().active_count(), 0);

        // A blocked writer is released by a reader arriving, and vice versa.
        for (peer_flags, my_flags) in [(O_WRONLY, O_RDONLY), (O_RDONLY, O_WRONLY)] {
            let (task, join) = spawn_peer(env, move |peer| {
                ret(peer.call("openat", &[AT_FDCWD, path, peer_flags, 0]))
            });
            wait_until_blocked(env, task);
            let mine = env.ok("openat", &[AT_FDCWD, path, my_flags, 0]);
            let theirs = join.join().unwrap();
            let (r, w) = if my_flags == O_RDONLY {
                (mine, theirs)
            } else {
                (theirs, mine)
            };
            assert_eq!(env.write_fd(w, b"hi"), 2);
            assert_eq!(env.read_fd(r, 4), b"hi");
            env.ok("close", &[r]);
            env.ok("close", &[w]);
        }
        assert_eq!(env.vfs.pipe_store().active_count(), 0);
    });
}

#[test]
fn pipe_write_cut_short_by_reader_close_raises_sigpipe() {
    each_arch(|env| {
        let fds = env.alloc(8);
        env.ok("pipe2", &[fds, 0]);
        let (r, w) = (u64::from(env.u32_at(fds)), u64::from(env.u32_at(fds + 4)));
        let cap = env.ok("fcntl", &[w, F_GETPIPE_SZ]);
        let data = env.alloc(2 * cap);
        let (task, join) = spawn_peer(env, move |peer| {
            // Fills the pipe, blocks, then returns the partial count once readers vanish.
            let first = ret(peer.call("write", &[w, data, 2 * cap]));
            let first_sig = peer.sigpipe_pending();
            let second = peer.call("write", &[w, data, 2 * cap]);
            (first, first_sig, second, peer.sigpipe_pending())
        });
        wait_until_blocked(env, task);
        env.ok("close", &[r]);
        let (first, first_sig, second, second_sig) = join.join().unwrap();
        assert_eq!(first, cap);
        assert!(
            first_sig,
            "a partial write that loses its readers still raises SIGPIPE"
        );
        assert_eq!(second, SyscallOutcome::Error(Errno::EPIPE));
        assert!(second_sig);
        env.ok("close", &[w]);
    });
}

#[test]
fn positional_io_on_pipes_is_espipe_before_access_mode() {
    each_arch(|env| {
        let fds = env.alloc(8);
        env.ok("pipe2", &[fds, 0]);
        let (r, w) = (u64::from(env.u32_at(fds)), u64::from(env.u32_at(fds + 4)));
        let buf = env.alloc(8);
        let iov = put_iovecs(env, &[(buf, 4)]);
        assert_eq!(env.err("pread64", &[w, buf, 4, 0]), Errno::ESPIPE);
        assert_eq!(env.err("pwrite64", &[r, buf, 4, 0]), Errno::ESPIPE);
        assert_eq!(env.err("preadv", &[w, iov, 1, 0]), Errno::ESPIPE);
        assert_eq!(env.err("pwritev", &[r, iov, 1, 0]), Errno::ESPIPE);
        // Seekable files still check the access mode.
        env.create("/tmp/f", b"data");
        let ro = env.open("/tmp/f", O_RDONLY, 0);
        assert_eq!(env.err("pwrite64", &[ro, buf, 4, 0]), Errno::EBADF);
        let dir = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        assert_eq!(env.err("pread64", &[dir, buf, 4, 0]), Errno::EISDIR);
        for fd in [r, w, ro, dir] {
            env.ok("close", &[fd]);
        }
    });
}

#[test]
fn open_directory_and_truncate_errnos_match_linux() {
    each_arch(|env| {
        let p = env.cstr("/tmp/d");
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        for flags in [O_TRUNC, O_RDONLY | O_TRUNC, O_WRONLY, O_RDWR] {
            assert_eq!(env.open_err("/tmp/d", flags), Errno::EISDIR, "{flags:o}");
        }
        for path in ["/tmp/d", "/tmp/d/", "/tmp/d/missing/", "/tmp/d/."] {
            assert_eq!(
                env.open_err(path, O_RDONLY | O_CREAT),
                Errno::EISDIR,
                "{path}"
            );
        }
        let direct = env.o_direct();
        assert_eq!(env.open_err("/tmp/d", O_RDONLY | direct), Errno::EINVAL);

        let (dir_flag, nofollow) = (env.o_directory(), env.o_nofollow());
        env.create("/tmp/f", b"contents");
        assert_eq!(env.open_err("/tmp/f", O_RDONLY | dir_flag), Errno::ENOTDIR);
        let (target, link) = (env.cstr("/tmp/d"), env.cstr("/tmp/link"));
        env.ok("symlinkat", &[target, AT_FDCWD, link]);
        assert_eq!(
            env.open_err("/tmp/link", O_RDONLY | dir_flag | nofollow),
            Errno::ENOTDIR
        );
        assert_eq!(env.open_err("/tmp/link", O_RDONLY | nofollow), Errno::ELOOP);
        let fd = env.open("/tmp/d", O_RDONLY | dir_flag | nofollow, 0);
        env.ok("close", &[fd]);

        // O_RDONLY | O_TRUNC truncates a regular file; the fd stays read-only.
        let fd = env.open("/tmp/f", O_RDONLY | O_TRUNC, 0);
        assert_eq!(env.stat_path("/tmp/f", 0).1, 0);
        let buf = env.put(b"x");
        assert_eq!(env.err("write", &[fd, buf, 1]), Errno::EBADF);
        // Opened files report O_LARGEFILE, as on 64-bit Linux.
        assert_eq!(env.ok("fcntl", &[fd, F_GETFL]), env.o_largefile());
        env.ok("close", &[fd]);
    });
}

#[test]
fn unlink_with_trailing_slash_names_what_is_there() {
    each_arch(|env| {
        let p = env.cstr("/tmp/d");
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        env.create("/tmp/f", b"");
        let dirfd = env.open("/tmp", O_RDONLY | env.o_directory(), 0);
        let unlink = |env: &mut Env, path: &str, flags: u64| {
            let p = env.cstr(path);
            env.err("unlinkat", &[AT_FDCWD, p, flags])
        };
        assert_eq!(unlink(env, "/tmp/missing", 0), Errno::ENOENT);
        assert_eq!(unlink(env, "/tmp/missing/", 0), Errno::ENOENT);
        assert_eq!(unlink(env, "/tmp/d/", 0), Errno::EISDIR);
        assert_eq!(unlink(env, "/tmp/d", 0), Errno::EISDIR);
        assert_eq!(unlink(env, "/tmp/f/", 0), Errno::ENOTDIR);
        assert_eq!(unlink(env, "/tmp/f", AT_REMOVEDIR), Errno::ENOTDIR);
        let rel = env.cstr("f/");
        assert_eq!(env.err("unlinkat", &[dirfd, rel, 0]), Errno::ENOTDIR);
        if env.arch == ArchKind::X86_64 {
            let p = env.cstr("/tmp/missing/");
            assert_eq!(env.err("unlink", &[p]), Errno::ENOENT);
        }
        // Nothing was removed on the way.
        assert_eq!(env.stat_path("/tmp/f", 0).0, S_IFREG | 0o644);
        let f = env.cstr("f");
        env.ok("unlinkat", &[dirfd, f, 0]);
        env.ok("close", &[dirfd]);
    });
}

#[test]
fn statx_reports_mount_root_and_mount_id() {
    const STATX_MNT_ID: u32 = 0x1000;
    const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;
    each_arch(|env| {
        env.create("/tmp/a", b"");
        env.create("/tmp/b", b"");
        let root = env.statx_mount(AT_FDCWD, "/", 0);
        let tmp = env.statx_mount(AT_FDCWD, "/tmp", 0);
        let a = env.statx_mount(AT_FDCWD, "/tmp/a", 0);
        let b = env.statx_mount(AT_FDCWD, "/tmp/b", 0);
        let etc = env.statx_mount(AT_FDCWD, "/dev", 0);
        for st in [root, tmp, a, b, etc] {
            assert_ne!(st.0 & STATX_MNT_ID, 0);
            assert_eq!(st.2 & STATX_ATTR_MOUNT_ROOT, STATX_ATTR_MOUNT_ROOT);
            assert_ne!(st.3, 0);
        }
        assert_eq!(root.1 & STATX_ATTR_MOUNT_ROOT, STATX_ATTR_MOUNT_ROOT);
        assert_eq!(tmp.1 & STATX_ATTR_MOUNT_ROOT, STATX_ATTR_MOUNT_ROOT);
        assert_eq!(a.1 & STATX_ATTR_MOUNT_ROOT, 0);
        assert_eq!(a.3, b.3);
        assert_eq!(a.3, tmp.3);
        assert_ne!(tmp.3, root.3);
        assert_ne!(etc.3, tmp.3);

        // AT_EMPTY_PATH on an fd agrees with the path.
        for (path, want_root) in [("/tmp", true), ("/tmp/a", false)] {
            let fd = env.open(path, O_RDONLY, 0);
            let st = env.statx_mount(fd, "", AT_EMPTY_PATH);
            assert_eq!(st.1 & STATX_ATTR_MOUNT_ROOT != 0, want_root, "{path}");
            assert_eq!(st.3, tmp.3);
            env.ok("close", &[fd]);
        }
    });
}

#[test]
fn renameat2_exchange_swaps_entries_and_rejects_ancestors() {
    each_arch(|env| {
        for d in ["/tmp/p1", "/tmp/p2", "/tmp/p1/dir"] {
            let p = env.cstr(d);
            env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        }
        env.create("/tmp/p1/f1", b"xyz");
        env.create("/tmp/p2/f2", b"abc");
        env.create("/tmp/p1/dir/child", b"");
        let rename = |env: &mut Env, a: &str, b: &str, flags: u64| {
            let (a, b) = (env.cstr(a), env.cstr(b));
            env.call("renameat2", &[AT_FDCWD, a, AT_FDCWD, b, flags])
        };
        let contents = |env: &mut Env, path: &str| {
            let fd = env.open(path, O_RDONLY, 0);
            let data = env.read_fd(fd, 16);
            env.ok("close", &[fd]);
            data
        };

        // Files in different parents; an open fd follows its file.
        let held = env.open("/tmp/p1/f1", O_RDONLY, 0);
        ret(rename(env, "/tmp/p1/f1", "/tmp/p2/f2", RENAME_EXCHANGE));
        assert_eq!(contents(env, "/tmp/p1/f1"), b"abc");
        assert_eq!(contents(env, "/tmp/p2/f2"), b"xyz");
        assert_eq!(env.read_fd(held, 16), b"xyz");
        env.ok("close", &[held]);
        // Same parent.
        env.create("/tmp/p1/g", b"g");
        ret(rename(env, "/tmp/p1/f1", "/tmp/p1/g", RENAME_EXCHANGE));
        assert_eq!(contents(env, "/tmp/p1/f1"), b"g");
        assert_eq!(contents(env, "/tmp/p1/g"), b"abc");

        // A non-empty directory and a file swap; each parent's link count follows.
        let (p1_links, p2_links) = (env.stat_path("/tmp/p1", 0).2, env.stat_path("/tmp/p2", 0).2);
        ret(rename(env, "/tmp/p1/dir", "/tmp/p2/f2", RENAME_EXCHANGE));
        assert_eq!(env.stat_path("/tmp/p1/dir", 0).0 & S_IFMT, S_IFREG);
        assert_eq!(contents(env, "/tmp/p1/dir"), b"xyz");
        assert_eq!(env.stat_path("/tmp/p2/f2", 0).0 & S_IFMT, S_IFDIR);
        assert_eq!(env.stat_path("/tmp/p2/f2/child", 0).0 & S_IFMT, S_IFREG);
        assert_eq!(env.stat_path("/tmp/p1", 0).2, p1_links - 1);
        assert_eq!(env.stat_path("/tmp/p2", 0).2, p2_links + 1);
        // `..` of the moved directory is its new parent.
        assert_eq!(
            env.stat_path("/tmp/p2/f2/..", 0).3,
            env.stat_path("/tmp/p2", 0).3
        );

        // A cwd moved by an exchange reports its new path.
        let (short, long) = ("/tmp/p1/a", "/tmp/p1/bbbbbbbb");
        for d in [short, long] {
            let p = env.cstr(d);
            env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        }
        let p = env.cstr(short);
        env.ok("chdir", &[p]);
        ret(rename(env, short, long, RENAME_EXCHANGE));
        let buf = env.alloc(64);
        let n = env.ok("getcwd", &[buf, 64]) as usize;
        assert_eq!(&env.read(buf, n)[..n - 1], long.as_bytes());
        let root = env.cstr("/");
        env.ok("chdir", &[root]);

        // Both names must exist; an ancestor never swaps with its descendant.
        let missing = SyscallOutcome::Error(Errno::ENOENT);
        assert_eq!(
            rename(env, "/tmp/p1", "/tmp/nope", RENAME_EXCHANGE),
            missing
        );
        assert_eq!(
            rename(env, "/tmp/nope", "/tmp/p1", RENAME_EXCHANGE),
            missing
        );
        let p = env.cstr("/tmp/p1/a/deep");
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
        for (x, y) in [
            ("/tmp/p1", "/tmp/p1/a"),
            ("/tmp/p1/a", "/tmp/p1"),
            ("/tmp/p1", "/tmp/p1/a/deep"),
            ("/tmp/p1/a/deep", "/tmp/p1"),
        ] {
            assert_eq!(
                rename(env, x, y, RENAME_EXCHANGE),
                SyscallOutcome::Error(Errno::EINVAL),
                "{x} {y}"
            );
        }
        assert_eq!(
            rename(
                env,
                "/tmp/p1/g",
                "/tmp/p2/f2",
                RENAME_EXCHANGE | RENAME_NOREPLACE
            ),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // RENAME_NOREPLACE onto `dir/.` names an existing entry.
        assert_eq!(
            rename(env, "/tmp/p1/a", "/tmp/p2/.", RENAME_NOREPLACE),
            SyscallOutcome::Error(Errno::EEXIST)
        );
    });
}

#[test]
fn o_path_open_of_fifo_socket_and_special_nodes_fstat_without_side_effects() {
    const O_PATH: u64 = 0o10000000;
    each_arch(|env| {
        ret(env.mknod("/tmp/fifo", S_IFIFO | 0o640, 0));
        ret(env.mknod("/tmp/sock", S_IFSOCK | 0o600, 0));
        ret(env.mknod("/tmp/blk", S_IFBLK | 0o600, 7 << 8));
        ret(env.mknod("/tmp/null", S_IFCHR | 0o666, (1 << 8) | 3));
        env.create("/tmp/reg", b"abc");
        let d = env.cstr("/tmp/dir");
        env.ok("mkdirat", &[AT_FDCWD, d, 0o755]);
        let (tgt, lnk) = (env.cstr("/tmp/reg"), env.cstr("/tmp/lnk"));
        env.ok("symlinkat", &[tgt, AT_FDCWD, lnk]);

        // O_PATH open of a FIFO must not block, must not create a pipe or touch refcounts,
        // and fstat must report S_IFIFO with the inode's mode and ino.
        let expected_fifo = env.stat_path("/tmp/fifo", 0);
        let fifo_fd = env.open("/tmp/fifo", O_PATH, 0);
        assert_eq!(env.vfs.pipe_store().active_count(), 0);
        let buf = env.alloc(env.stat_size() as u64);
        env.ok("fstat", &[fifo_fd, buf]);
        assert_eq!(env.stat_fields(buf), expected_fifo);
        assert_eq!(env.stat_fields(buf).0 & S_IFMT, S_IFIFO);
        // I/O and pipe fcntl on an O_PATH FIFO must fail with EBADF (not ENOSYS).
        let io_buf = env.alloc(8);
        assert_eq!(env.err("read", &[fifo_fd, io_buf, 8]), Errno::EBADF);
        assert_eq!(env.err("write", &[fifo_fd, io_buf, 1]), Errno::EBADF);
        assert_eq!(env.err("fcntl", &[fifo_fd, F_GETPIPE_SZ]), Errno::EBADF);
        // A non-blocking writer still sees ENXIO (O_PATH open is not a reader).
        assert_eq!(
            env.open_err("/tmp/fifo", O_WRONLY | O_NONBLOCK),
            Errno::ENXIO
        );
        env.ok("close", &[fifo_fd]);
        assert_eq!(env.vfs.pipe_store().active_count(), 0);

        // O_PATH open of a Unix socket, block device, char device, regular file, dir, symlink.
        let nofollow = env.o_nofollow();
        for (path, flags, expected_type) in [
            ("/tmp/sock", O_PATH, S_IFSOCK),
            ("/tmp/blk", O_PATH, S_IFBLK),
            ("/tmp/null", O_PATH, S_IFCHR),
            ("/tmp/reg", O_PATH, S_IFREG),
            ("/tmp/dir", O_PATH, S_IFDIR),
            ("/tmp/lnk", O_PATH | nofollow, S_IFLNK),
        ] {
            let expected = env.stat_path(path, AT_SYMLINK_NOFOLLOW);
            let fd = env.open(path, flags, 0);
            let sb = env.alloc(env.stat_size() as u64);
            env.ok("fstat", &[fd, sb]);
            let got = env.stat_fields(sb);
            assert_eq!(got, expected, "fstat mismatch for O_PATH {path}");
            assert_eq!(got.0 & S_IFMT, expected_type, "file type for {path}");
            assert_eq!(env.err("read", &[fd, io_buf, 1]), Errno::EBADF, "{path}");
            env.ok("close", &[fd]);
        }
    });
}

#[test]
fn o_path_ioctl_returns_ebadf() {
    use rvisor_kernel_net::sockabi::{
        FIONBIO, FIONREAD, IFREQ_LEN, SIOCGIFADDR, SIOCGIFFLAGS, SIOCGIFHWADDR, SIOCGIFINDEX,
        SIOCGIFMTU, SIOCGIFNETMASK,
    };

    const O_PATH: u64 = 0o10000000;
    const TCGETS: u64 = 0x5401;

    each_arch(|env| {
        ret(env.mknod("/tmp/sock", S_IFSOCK | 0o600, 0));
        env.create("/tmp/reg", b"abc");

        let arg = env.alloc(IFREQ_LEN as u64);
        let cmds = [
            SIOCGIFFLAGS,
            SIOCGIFADDR,
            SIOCGIFNETMASK,
            SIOCGIFMTU,
            SIOCGIFHWADDR,
            SIOCGIFINDEX,
            FIONBIO,
            FIONREAD,
            TCGETS,
        ];

        for path in ["/tmp/sock", "/tmp/reg"] {
            let fd = env.open(path, O_PATH, 0);
            for cmd in cmds {
                assert_eq!(
                    env.err("ioctl", &[fd, cmd, arg]),
                    Errno::EBADF,
                    "ioctl({path}, {cmd:#x}) on O_PATH fd must return EBADF"
                );
            }
            env.ok("close", &[fd]);
        }
    });
}

#[test]
fn unlink_and_rmdir_dot_dotdot_and_trailing_slash_errnos_match_linux() {
    each_arch(|env| {
        let d = env.cstr("/tmp/dir");
        env.ok("mkdirat", &[AT_FDCWD, d, 0o755]);
        env.create("/tmp/file", b"x");

        let unlink = |env: &mut Env, path: &str, flags: u64| {
            let p = env.cstr(path);
            env.err("unlinkat", &[AT_FDCWD, p, flags])
        };

        // Non-AT_REMOVEDIR unlink of `.`, `..`, `dir/.`, `dir/./`, `dir/..`, `dir/../`, `dir/`, `/`.
        for path in [
            ".",
            "..",
            "/tmp/dir/.",
            "/tmp/dir/./",
            "/tmp/dir/..",
            "/tmp/dir/../",
            "/tmp/dir/",
            "/",
        ] {
            assert_eq!(unlink(env, path, 0), Errno::EISDIR, "unlink({path:?})");
        }
        for path in ["/tmp/file/", "/tmp/file/.", "/tmp/file/./"] {
            assert_eq!(unlink(env, path, 0), Errno::ENOTDIR, "unlink({path:?})");
        }

        // AT_REMOVEDIR (rmdir) errnos.
        for path in [".", "/tmp/dir/.", "/tmp/dir/./"] {
            assert_eq!(
                unlink(env, path, AT_REMOVEDIR),
                Errno::EINVAL,
                "rmdir({path:?})"
            );
        }
        for path in ["..", "/tmp/dir/..", "/tmp/dir/../"] {
            assert_eq!(
                unlink(env, path, AT_REMOVEDIR),
                Errno::ENOTEMPTY,
                "rmdir({path:?})"
            );
        }
        assert_eq!(unlink(env, "/tmp/file/", AT_REMOVEDIR), Errno::ENOTDIR);
        assert_eq!(unlink(env, "/", AT_REMOVEDIR), Errno::EBUSY);
    });
}

#[test]
fn fifo_blocked_open_survives_stop_the_world_and_unblocks_on_writer() {
    use rvisor_kernel_sys::RestartKind;
    use rvisor_kernel_task::StopTheWorldCoordinator;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    each_arch(|env| {
        ret(env.mknod("/tmp/fifo", S_IFIFO | 0o644, 0));
        let path = env.cstr("/tmp/fifo");
        let restarts = Arc::new(AtomicUsize::new(0));
        let restarts_peer = Arc::clone(&restarts);

        // Peer task blocks in open("/tmp/fifo", O_RDONLY), parking cleanly on STW restart.
        let (peer_task, join_peer) = spawn_peer(env, move |peer| {
            loop {
                match peer.call("openat", &[AT_FDCWD, path, O_RDONLY, 0]) {
                    SyscallOutcome::Return(fd) => return fd,
                    SyscallOutcome::Restart(RestartKind::StopTheWorld) => {
                        let owner = peer.owner.take().unwrap();
                        let (owner, parked) =
                            peer.p.tasks.park_if_stop_requested(owner, &mut peer.thread);
                        peer.owner = Some(owner);
                        assert!(parked, "peer must observe stop-the-world park");
                        restarts_peer.fetch_add(1, Ordering::Release);
                    }
                    other => panic!("unexpected openat outcome: {other:?}"),
                }
            }
        });
        wait_until_blocked(env, peer_task);

        // Run a stop-the-world pause while the peer is blocked in FIFO open.
        let tasks_coord = Arc::clone(&env.tasks);
        let q_coord = Arc::clone(&env._quiescence);
        let vfs_coord = Arc::clone(&env.vfs);
        let coord = std::thread::spawn(move || {
            let stw = StopTheWorldCoordinator::new();
            let guard = stw
                .stop_the_world(&tasks_coord, &q_coord, Duration::from_secs(5), |_| {})
                .expect("stop-the-world must succeed while a task is blocked in FIFO open");
            assert!(
                guard.parked_tasks().contains(&peer_task),
                "blocked FIFO reader must be parked during STW"
            );
            assert_eq!(
                vfs_coord.pipe_store().active_count(),
                0,
                "abandoned FIFO open must leave no dangling pipe refcount during STW"
            );
            guard.resume();
        });

        // Park the main Env task so STW can complete.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let owner = env.owner.take().unwrap();
            let (owner, parked) = env.tasks.park_if_stop_requested(owner, &mut env.thread);
            env.owner = Some(owner);
            if parked {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "main task never observed STW request"
            );
            std::thread::yield_now();
        }
        coord.join().unwrap();

        // Wait for the peer to re-enter open("/tmp/fifo", O_RDONLY) after resume.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while restarts.load(Ordering::Acquire) < 1 {
            assert!(std::time::Instant::now() < deadline, "peer never restarted");
            std::thread::yield_now();
        }
        wait_until_blocked(env, peer_task);

        // A writer opening the FIFO now unblocks the reader cleanly.
        let w = env.ok("openat", &[AT_FDCWD, path, O_WRONLY, 0]);
        let r = join_peer.join().unwrap();
        assert_eq!(env.write_fd(w, b"stw-ok"), 6);
        assert_eq!(env.read_fd(r, 8), b"stw-ok");
        env.ok("close", &[r]);
        env.ok("close", &[w]);
        assert_eq!(env.vfs.pipe_store().active_count(), 0);
    });
}

#[test]
fn tmpfs_linked_and_mapped_at_exit_tears_down_with_zero_leaks() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let initial = vec![0xABu8; 2 * PAGE as usize];
        env.create("/tmp/still_linked", &initial);
        let fd = env.open("/tmp/still_linked", O_RDWR, 0);

        // Map the still-linked TmpFs file both MAP_SHARED and MAP_PRIVATE, and dirty both.
        let SyscallOutcome::Return(shared_va) = mmap(
            &mut env,
            2 * PAGE,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        ) else {
            panic!("tmpfs MAP_SHARED failed");
        };
        let SyscallOutcome::Return(priv_va) = mmap(
            &mut env,
            2 * PAGE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE,
            fd,
            0,
        ) else {
            panic!("tmpfs MAP_PRIVATE failed");
        };
        env.write(shared_va, b"shared-page0");
        env.write(shared_va + PAGE, b"shared-page1");
        env.write(priv_va, b"private-cow0");
        env.write(priv_va + PAGE, b"private-cow1");
        let fc = env
            .vfs
            .file_content_for_fd(&env.thread, &env.fds, fd as u32)
            .unwrap()
            .expect("mapped tmpfs file has a FileContent");
        let pool = Arc::clone(env.mm.pool());
        assert!(
            pool.live_frames() > 1,
            "faulted TmpFs + CoW pages must allocate live frames"
        );
        assert_eq!(env.tmp.stats().used_inodes, 2, "root + still_linked");

        // Guest exits with `/tmp/still_linked` STILL LINKED, STILL OPEN, and STILL MAPPED.
        // Run the warden teardown order: destroy address space -> close fds -> release file contents.
        env.mm
            .destroy_address_space(&env.thread, env.as_handle)
            .expect("destroy_address_space");
        env.vfs.close_all_fds(&env.thread, &env.fds);
        env.vfs.release_file_contents(&env.thread);

        assert!(
            env.mm.file_content_size(fc).is_err(),
            "{arch:?}: FileContent for still-linked TmpFs file must be destroyed at teardown"
        );
        assert_eq!(
            env.vfs.file_table().stats().live_rows,
            0,
            "{arch:?}: zero file descriptions may leak after teardown"
        );
        assert_eq!(
            env.tmp.filesystem().memory_stats().inode_live_rows,
            2,
            "{arch:?}: no leaked inodes (only root + still_linked)"
        );

        // Dropping the sandbox without unlinking `/tmp/still_linked` must free every frame.
        env.teardown();
        assert_eq!(
            pool.live_frames(),
            0,
            "{arch:?}: zero frames may leak after teardown of a linked+mapped TmpFs file"
        );
    }
}

#[test]
fn procfs_task_comm_libcuda_syscalls() {
    const O_TRUNC: u64 = 0o1000;
    const PR_GET_NAME: u64 = 16;

    each_arch(|env| {
        // Mount `/proc` on the test VFS.
        let proc_dir = env.cstr("/proc");
        env.ok("mkdirat", &[AT_FDCWD, proc_dir, 0o755]);
        let _procfs = env
            .vfs
            .mount_procfs(
                &env.thread,
                env.fs_ctx,
                b"/proc",
                rvisor_kernel_fs::ProcFsConfig::default(),
            )
            .unwrap();

        // Name the main thread (TID 1), spawn a helper thread (TID 2) in the same thread group,
        // and spawn a separate process (PID 3, TID 3).
        env.tasks.set_comm(env._task, b"main_app");
        let init_owner = env.owner.as_ref().expect("init owner");
        let worker = env
            .tasks
            .clone_thread_with_options(
                init_owner,
                rvisor_kernel_task::ThreadCloneOptions::default(),
                &env.thread,
            )
            .unwrap();
        assert_eq!(worker.tid, 2);

        let other = env
            .tasks
            .fork_process(
                init_owner,
                rvisor_kernel_task::ForkOptions::default(),
                &env.thread,
            )
            .unwrap();
        assert_eq!(other.tid, 3);
        env.tasks.set_comm(other.task, b"other_proc");

        let _tgid_guard = rvisor_kernel_fs::enter_proc_tgid(1);

        // Exact libcuda.so syscall: openat(AT_FDCWD, "/proc/self/task/2/comm",
        // O_WRONLY|O_CREAT|O_TRUNC, 0666) and write "cuda00001400006".
        let comm_path = env.cstr("/proc/self/task/2/comm");
        let fd = env.ok(
            "openat",
            &[AT_FDCWD, comm_path, O_WRONLY | O_CREAT | O_TRUNC, 0o666],
        );
        let payload = env.put(b"cuda00001400006");
        assert_eq!(env.ok("write", &[fd, payload, 15]), 15);
        env.ok("close", &[fd]);

        // Read back via `/proc/self/task/2/comm` and `/proc/1/task/2/comm`.
        for path in ["/proc/self/task/2/comm", "/proc/1/task/2/comm"] {
            let p = env.cstr(path);
            let rfd = env.ok("openat", &[AT_FDCWD, p, O_RDONLY, 0]);
            let buf = env.alloc(64);
            let n = env.ok("read", &[rfd, buf, 64]) as usize;
            assert_eq!(&env.read(buf, n), b"cuda00001400006\n");
            env.ok("close", &[rfd]);
        }

        // Main thread's `comm` (via `/proc/self/comm` and `prctl(PR_GET_NAME)`) is unchanged.
        let self_comm = env.cstr("/proc/self/comm");
        let rfd = env.ok("openat", &[AT_FDCWD, self_comm, O_RDONLY, 0]);
        let buf = env.alloc(64);
        let n = env.ok("read", &[rfd, buf, 64]) as usize;
        assert_eq!(&env.read(buf, n), b"main_app\n");
        env.ok("close", &[rfd]);

        let pr_buf = env.alloc(16);
        env.ok("prctl", &[PR_GET_NAME, pr_buf]);
        assert_eq!(&env.read(pr_buf, 9), b"main_app\0");

        // `newfstatat` / `fstat` return S_IFDIR / S_IFREG appropriately.
        assert_eq!(env.stat_path("/proc/self/task", 0).0 & S_IFMT, S_IFDIR);
        assert_eq!(env.stat_path("/proc/self/task/2", 0).0 & S_IFMT, S_IFDIR);
        assert_eq!(
            env.stat_path("/proc/self/task/2/comm", 0).0 & S_IFMT,
            S_IFREG
        );

        let stat_fd = env.ok("openat", &[AT_FDCWD, comm_path, O_RDONLY, 0]);
        let st_buf = env.alloc(256);
        env.ok("fstat", &[stat_fd, st_buf]);
        let mode_off = match env.arch {
            ArchKind::Arm64 => 16,
            ArchKind::X86_64 => 24,
        };
        let fstat_mode = u32::from_le_bytes(env.read(st_buf + mode_off, 4).try_into().unwrap());
        assert_eq!(fstat_mode & S_IFMT, S_IFREG);
        env.ok("close", &[stat_fd]);

        // `getdents64` on `/proc/self/task` lists live TIDs [1, 2] (not 3).
        let read_task_tids = |env: &mut Env| -> BTreeSet<String> {
            let p = env.cstr("/proc/self/task");
            let dfd = env.ok("openat", &[AT_FDCWD, p, O_RDONLY, 0]);
            let dbuf = env.alloc(4096);
            let mut names = BTreeSet::new();
            loop {
                let n = env.ok("getdents64", &[dfd, dbuf, 4096]) as usize;
                if n == 0 {
                    break;
                }
                for (_, _, _, name) in parse_dirents(&env.read(dbuf, n)) {
                    names.insert(name);
                }
            }
            env.ok("close", &[dfd]);
            names
        };
        let tids = read_task_tids(env);
        assert!(tids.contains("1"));
        assert!(tids.contains("2"));
        assert!(!tids.contains("3"));

        // Nonexistent TID and TID belonging to another process return ENOENT.
        let missing = env.cstr("/proc/self/task/999/comm");
        assert_eq!(
            env.err(
                "openat",
                &[AT_FDCWD, missing, O_WRONLY | O_CREAT | O_TRUNC, 0o666]
            ),
            Errno::ENOENT
        );
        let foreign = env.cstr("/proc/self/task/3/comm");
        assert_eq!(
            env.err("openat", &[AT_FDCWD, foreign, O_RDONLY, 0]),
            Errno::ENOENT
        );

        // Cross-process `comm` writes (`/proc/3/comm` and `/proc/3/task/3/comm`)
        // must fail with EINVAL and leave process 3's comm unchanged.
        for other_path in ["/proc/3/comm", "/proc/3/task/3/comm"] {
            let p = env.cstr(other_path);
            let wfd = env.ok(
                "openat",
                &[AT_FDCWD, p, O_WRONLY | O_CREAT | O_TRUNC, 0o666],
            );
            let bad = env.put(b"hijacked");
            assert_eq!(env.err("write", &[wfd, bad, 8]), Errno::EINVAL);
            env.ok("close", &[wfd]);

            let rfd = env.ok("openat", &[AT_FDCWD, p, O_RDONLY, 0]);
            let rbuf = env.alloc(64);
            let n = env.ok("read", &[rfd, rbuf, 64]) as usize;
            assert_eq!(&env.read(rbuf, n), b"other_proc\n");
            env.ok("close", &[rfd]);
        }

        // Exiting worker TID 2 removes it from `getdents64` and makes lookup return ENOENT.
        assert!(!env.tasks.exit_task(worker.owner, 0, &env.thread));
        let tids_after = read_task_tids(env);
        assert!(tids_after.contains("1"));
        assert!(!tids_after.contains("2"));
        assert_eq!(
            env.err(
                "openat",
                &[AT_FDCWD, comm_path, O_WRONLY | O_CREAT | O_TRUNC, 0o666]
            ),
            Errno::ENOENT
        );

        assert!(env.tasks.exit_task(other.owner, 0, &env.thread));
    });
}

#[test]
fn rlimit_fsize_enforced_for_regular_and_extent_files_and_exempt_for_non_regular() {
    use rvisor_kernel_abi::signal::{SI_USER, SIGXFSZ};
    use rvisor_kernel_task::{RLIM_INFINITY, RLIMIT_FSIZE};

    let set_fsize = |env: &mut Env, limit: u64| {
        let rlim = env.alloc(16);
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&limit.to_le_bytes());
        raw[8..16].copy_from_slice(&RLIM_INFINITY.to_le_bytes());
        env.write(rlim, &raw);
        env.ok("prlimit64", &[0, RLIMIT_FSIZE as u64, rlim, 0]);
    };
    let take_sigxfsz = |env: &mut Env| -> bool {
        let owner = env.owner.as_ref().expect("init owner");
        let sig = env.tasks.dequeue_deliverable_signal(owner, &env.thread);
        if let Some(d) = sig {
            assert_eq!(d.signo, SIGXFSZ, "unexpected pending signal {:?}", d.signo);
            assert_eq!(d.info.signo, SIGXFSZ);
            assert_eq!(d.info.code, SI_USER);
            let si_pid = i32::from_le_bytes(d.info.fields[0..4].try_into().unwrap());
            let si_uid = u32::from_le_bytes(d.info.fields[4..8].try_into().unwrap());
            assert_eq!(si_pid, 1, "SIGXFSZ si_pid must match caller tgid");
            assert_eq!(si_uid, 0, "SIGXFSZ si_uid must match caller uid");
            true
        } else {
            false
        }
    };
    let make_iov = |env: &mut Env, parts: &[(u64, u64)]| -> u64 {
        let mut raw = Vec::with_capacity(parts.len() * 16);
        for &(base, len) in parts {
            raw.extend_from_slice(&base.to_le_bytes());
            raw.extend_from_slice(&len.to_le_bytes());
        }
        env.put(&raw)
    };

    each_arch(|env| {
        // Exercise BOTH TmpFs (`FileKind::REGULAR`) and ExtentFs (`FileKind::EXTENT_FILE`).
        for path in ["/tmp/rlimit_fsize.bin", "/img/rlimit_fsize.bin"] {
            set_fsize(env, 100);
            let fd = env.open(path, O_CREAT | O_RDWR, 0o644);
            let data = env.put(&[b'A'; 128]);

            // 1. Write within limit succeeds without SIGXFSZ.
            assert_eq!(env.ok("write", &[fd, data, 60]), 60);
            assert!(!take_sigxfsz(env));

            // 2. Write crossing limit truncates to `limit - offset` (40) without SIGXFSZ.
            assert_eq!(env.ok("write", &[fd, data, 60]), 40);
            assert!(!take_sigxfsz(env));

            // 3. Write starting at/past limit returns EFBIG and queues SIGXFSZ.
            assert_eq!(env.err("write", &[fd, data, 10]), Errno::EFBIG);
            assert!(take_sigxfsz(env));

            // 4. Zero-byte write at/past limit returns 0 with no EFBIG and no SIGXFSZ.
            assert_eq!(env.ok("write", &[fd, data, 0]), 0);
            assert!(!take_sigxfsz(env));

            // 5. pwrite64 at explicit offset 80 with len 50 truncates to 20 (no SIGXFSZ).
            assert_eq!(env.ok("pwrite64", &[fd, data, 50, 80]), 20);
            assert!(!take_sigxfsz(env));

            // 6. pwrite64 at offset 100 with len 10 -> EFBIG + SIGXFSZ; len 0 -> 0.
            assert_eq!(env.err("pwrite64", &[fd, data, 10, 100]), Errno::EFBIG);
            assert!(take_sigxfsz(env));
            assert_eq!(env.ok("pwrite64", &[fd, data, 0, 100]), 0);
            assert!(!take_sigxfsz(env));

            // 7. writev & pwritev partial truncation and EFBIG + SIGXFSZ.
            env.ok("lseek", &[fd, 75, SEEK_SET]);
            let iov = make_iov(env, &[(data, 15), (data, 30)]);
            assert_eq!(env.ok("writev", &[fd, iov, 2]), 25);
            assert!(!take_sigxfsz(env));
            assert_eq!(env.err("writev", &[fd, iov, 2]), Errno::EFBIG);
            assert!(take_sigxfsz(env));

            assert_eq!(env.ok("pwritev", &[fd, iov, 2, 90]), 10);
            assert!(!take_sigxfsz(env));
            assert_eq!(env.err("pwritev", &[fd, iov, 2, 100]), Errno::EFBIG);
            assert!(take_sigxfsz(env));

            // 8. O_APPEND uses current file size (100) even when fd offset is 0 or pwrite64 offset is 0.
            let afd = env.open(path, O_WRONLY | O_APPEND, 0);
            assert_eq!(env.err("write", &[afd, data, 10]), Errno::EFBIG);
            assert!(take_sigxfsz(env));
            assert_eq!(env.err("pwrite64", &[afd, data, 10, 0]), Errno::EFBIG);
            assert!(take_sigxfsz(env));
            env.ok("close", &[afd]);
            env.ok("close", &[fd]);
        }

        // 9. Non-regular files (pipe and `/dev/null`) are exempt from RLIMIT_FSIZE.
        set_fsize(env, 16);
        let big = env.put(&[b'Z'; 200]);
        let pipe_fds = env.alloc(8);
        env.ok("pipe2", &[pipe_fds, 0]);
        let (pr, pw) = (
            u64::from(env.u32_at(pipe_fds)),
            u64::from(env.u32_at(pipe_fds + 4)),
        );
        assert_eq!(env.ok("write", &[pw, big, 200]), 200);
        assert!(!take_sigxfsz(env));
        env.ok("close", &[pr]);
        env.ok("close", &[pw]);

        let null_fd = env.open("/dev/null", O_WRONLY, 0);
        assert_eq!(env.ok("write", &[null_fd, big, 200]), 200);
        assert!(!take_sigxfsz(env));
        env.ok("close", &[null_fd]);

        // 10. RLIM_INFINITY restores unrestricted writes.
        set_fsize(env, RLIM_INFINITY);
        let fd = env.open("/tmp/rlimit_inf.bin", O_CREAT | O_RDWR, 0o644);
        assert_eq!(env.ok("write", &[fd, big, 200]), 200);
        assert!(!take_sigxfsz(env));
        env.ok("close", &[fd]);
    });
}

#[test]
fn rlimit_as_enforced_for_mmap_map_fixed_and_brk() {
    use rvisor_kernel_abi::mm::{
        MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, PROT_NONE, PROT_READ, PROT_WRITE,
    };
    use rvisor_kernel_task::{RLIM_INFINITY, RLIMIT_AS};

    let set_as = |env: &mut Env, limit: u64| {
        let rlim = env.alloc(16);
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&limit.to_le_bytes());
        raw[8..16].copy_from_slice(&RLIM_INFINITY.to_le_bytes());
        env.write(rlim, &raw);
        env.ok("prlimit64", &[0, RLIMIT_AS as u64, rlim, 0]);
    };

    each_arch(|env| {
        let page = env.mm.layout().page_size;
        let base_vm = env.mm.total_vm(env.as_handle).unwrap();
        // Allow exactly 4 pages of headroom beyond current total_vm.
        set_as(env, base_vm + 4 * page);

        // 1. PROT_NONE anonymous mapping exceeding RLIMIT_AS fails with ENOMEM
        //    (RLIMIT_AS covers PROT_NONE too, unlike RLIMIT_DATA).
        assert_eq!(
            env.err(
                "mmap",
                &[
                    0,
                    8 * page,
                    PROT_NONE as u64,
                    (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                    u64::MAX,
                    0,
                ],
            ),
            Errno::ENOMEM
        );

        // 2. Mapping within the 4-page headroom succeeds.
        let va = env.ok(
            "mmap",
            &[
                0,
                4 * page,
                (PROT_READ | PROT_WRITE) as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ],
        );

        // 3. Another 1-page mapping now exceeds RLIMIT_AS -> ENOMEM.
        assert_eq!(
            env.err(
                "mmap",
                &[
                    0,
                    page,
                    PROT_READ as u64,
                    (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                    u64::MAX,
                    0,
                ],
            ),
            Errno::ENOMEM
        );

        // 4. MAP_FIXED replacing the exact existing 4-page range has net delta 0 -> succeeds!
        let replaced = env.ok(
            "mmap",
            &[
                va,
                4 * page,
                PROT_READ as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as u64,
                u64::MAX,
                0,
            ],
        );
        assert_eq!(replaced, va);

        // 5. Unaligned MAP_FIXED still returns EINVAL even when RLIMIT_AS is tight.
        assert_eq!(
            env.err(
                "mmap",
                &[
                    va + 1,
                    8 * page,
                    PROT_READ as u64,
                    (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED) as u64,
                    u64::MAX,
                    0,
                ],
            ),
            Errno::EINVAL
        );

        // 6. brk growth past RLIMIT_AS leaves the program break unchanged.
        let cur_brk = env.ok("brk", &[0]);
        assert_eq!(env.ok("brk", &[cur_brk + 2 * page]), cur_brk);

        // 7. Unmapping frees headroom; raising RLIMIT_AS to RLIM_INFINITY lifts limit.
        env.ok("munmap", &[va, 4 * page]);
        let va2 = env.ok(
            "mmap",
            &[
                0,
                2 * page,
                PROT_READ as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ],
        );
        env.ok("munmap", &[va2, 2 * page]);
        set_as(env, RLIM_INFINITY);
        let big = env.ok(
            "mmap",
            &[
                0,
                16 * page,
                PROT_NONE as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ],
        );
        env.ok("munmap", &[big, 16 * page]);
    });
}

#[test]
fn partial_write_across_sigsegv_and_sigbus_page_boundaries() {
    let make_iov = |env: &mut Env, parts: &[(u64, u64)]| -> u64 {
        let mut raw = Vec::with_capacity(parts.len() * 16);
        for &(base, len) in parts {
            raw.extend_from_slice(&base.to_le_bytes());
            raw.extend_from_slice(&len.to_le_bytes());
        }
        env.put(&raw)
    };

    each_arch(|env| {
        // --- Case A: SIGSEGV boundary ([valid_page, unmapped_page]) ---
        let segv_base = env.ok(
            "mmap",
            &[
                0,
                2 * PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1i64 as u64,
                0,
            ],
        );
        env.write(segv_base, &[0x33u8; PAGE as usize]);
        env.ok("munmap", &[segv_base + PAGE, PAGE]);

        // --- Case B: SIGBUS boundary ([valid_page, beyond_eof_mapped_file_page]) ---
        let src_fd = env.open("/tmp/one_page.bin", O_CREAT | O_RDWR, 0o644);
        let one_page = vec![0x77u8; PAGE as usize];
        env.write_fd(src_fd, &one_page);
        let bus_base = env.ok("mmap", &[0, 2 * PAGE, PROT_READ, MAP_PRIVATE, src_fd, 0]);
        env.ok("close", &[src_fd]);

        let out_fd = env.open("/tmp/partial_out.bin", O_CREAT | O_RDWR, 0o644);

        for (label, base) in [("SIGSEGV", segv_base), ("SIGBUS", bus_base)] {
            // write(fd, base, 8192) -> writes valid 4096 bytes.
            env.ok("lseek", &[out_fd, 0, SEEK_SET]);
            assert_eq!(env.ok("write", &[out_fd, base, 2 * PAGE]), PAGE, "{label}");

            // pwrite64(fd, base, 8192, 0) -> writes valid 4096 bytes.
            assert_eq!(
                env.ok("pwrite64", &[out_fd, base, 2 * PAGE, 0]),
                PAGE,
                "{label}"
            );

            // Unaligned start (base + 2048, len 4096) -> writes 2048 bytes.
            assert_eq!(
                env.ok("pwrite64", &[out_fd, base + 2048, PAGE, 0]),
                2048,
                "{label}"
            );

            // writev / pwritev with [{4096 valid}, {4096 valid + 4096 faulting}] -> 8192 bytes!
            let iov = make_iov(env, &[(base, PAGE), (base, 2 * PAGE)]);
            env.ok("lseek", &[out_fd, 0, SEEK_SET]);
            assert_eq!(env.ok("writev", &[out_fd, iov, 2]), 2 * PAGE, "{label}");
            assert_eq!(env.ok("pwritev", &[out_fd, iov, 2, 0]), 2 * PAGE, "{label}");

            // Faulting at byte 0 still returns -EFAULT for all four syscalls.
            let bad = base + PAGE;
            let bad_iov = make_iov(env, &[(bad, PAGE)]);
            assert_eq!(
                env.err("write", &[out_fd, bad, PAGE]),
                Errno::EFAULT,
                "{label}"
            );
            assert_eq!(
                env.err("pwrite64", &[out_fd, bad, PAGE, 0]),
                Errno::EFAULT,
                "{label}"
            );
            assert_eq!(
                env.err("writev", &[out_fd, bad_iov, 1]),
                Errno::EFAULT,
                "{label}"
            );
            assert_eq!(
                env.err("pwritev", &[out_fd, bad_iov, 1, 0]),
                Errno::EFAULT,
                "{label}"
            );
        }

        env.ok("close", &[out_fd]);
    });
}

/// Issue #554: `TIOCGPTPEER`, `TIOCSTI`, `TIOCMGET`, and `TIOCVHANGUP` on both
/// `Arm64` and `X86_64` syscall dispatch tables.
#[test]
fn tty_followups_pty_ioctls() {
    use rvisor_kernel_abi::signal::{SIGCONT, SIGHUP, SIGTSTP};
    use rvisor_kernel_fs::{
        PTY_MODEM_BITS, TIOCGPGRP, TIOCGPTPEER, TIOCMGET, TIOCSCTTY, TIOCSPTLCK, TIOCSTI,
        TIOCVHANGUP,
    };
    use rvisor_kernel_task::{CAP_SYS_ADMIN, CapSets};

    const F_GETFL: u64 = 3;
    const FD_CLOEXEC: u64 = 1;

    each_arch(|env| {
        // Bind `fs_ctx` into init task handles so `session_clear_tty` can find it.
        let _ = env.tasks.swap_fs_context(env._task, env.fs_ctx);

        // Open `/dev/ptmx` -> master fd.
        let ptmx = env.cstr("/dev/ptmx");
        let master = env.ok("openat", &[AT_FDCWD, ptmx, O_RDWR | O_NONBLOCK, 0]);

        // Locked PTY: `TIOCGPTPEER` returns `EIO`.
        assert_eq!(
            env.err(
                "ioctl",
                &[master, TIOCGPTPEER, O_RDWR | O_CLOEXEC | O_NONBLOCK]
            ),
            Errno::EIO
        );

        // Unlock PTY via `TIOCSPTLCK(0)`.
        let zero_ptr = env.put(&0i32.to_le_bytes());
        env.ok("ioctl", &[master, TIOCSPTLCK, zero_ptr]);

        // `TIOCGPTPEER` opens a slave fd directly with `O_CLOEXEC | O_NONBLOCK`.
        let peer = env.ok(
            "ioctl",
            &[master, TIOCGPTPEER, O_RDWR | O_CLOEXEC | O_NONBLOCK],
        );
        assert_eq!(env.ok("fcntl", &[peer, F_GETFD, 0]), FD_CLOEXEC);
        assert_ne!(env.ok("fcntl", &[peer, F_GETFL, 0]) & O_NONBLOCK, 0);

        // Calling `TIOCGPTPEER` on a slave fd returns `ENOTTY`.
        assert_eq!(
            env.err("ioctl", &[peer, TIOCGPTPEER, O_RDWR]),
            Errno::ENOTTY
        );

        // Data flows master -> peer slave.
        let hi = env.put(b"hi\n");
        assert_eq!(env.ok("write", &[master, hi, 3]), 3);
        let rbuf = env.alloc(16);
        let n = env.ok("read", &[peer, rbuf, 16]) as usize;
        assert_eq!(&env.read(rbuf, n), b"hi\n");

        // `TIOCMGET` writes `PTY_MODEM_BITS` (`0x166`) on both master and slave.
        for fd in [master, peer] {
            let mptr = env.alloc(4);
            env.ok("ioctl", &[fd, TIOCMGET, mptr]);
            let bits = i32::from_le_bytes(env.read(mptr, 4).try_into().unwrap());
            assert_eq!(bits, PTY_MODEM_BITS);
        }

        // `TIOCSTI`: without ctty AND without `CAP_SYS_ADMIN`, returns `EPERM`.
        // First clear ctty (it was acquired by `TIOCGPTPEER` without `O_NOCTTY` since init is session leader).
        assert!(env.vfs.controlling_tty(env.fs_ctx).unwrap().is_some());
        let z_ptr = env.put(b"Z");
        let nl_ptr = env.put(b"\n");
        // With ctty (even after dropping `CAP_SYS_ADMIN`), `TIOCSTI` succeeds.
        let orig_caps = env.tasks.caps(env._task);
        let no_admin = CapSets {
            effective: orig_caps.effective & !(1u64 << CAP_SYS_ADMIN),
            ..orig_caps
        };
        env.tasks.set_caps(env._task, no_admin).unwrap();
        env.ok("ioctl", &[peer, TIOCSTI, z_ptr]);
        env.ok("ioctl", &[peer, TIOCSTI, nl_ptr]);
        let n = env.ok("read", &[peer, rbuf, 16]) as usize;
        assert_eq!(&env.read(rbuf, n), b"Z\n");

        // `TIOCVHANGUP` without `CAP_SYS_ADMIN` returns `EPERM`.
        assert_eq!(env.err("ioctl", &[peer, TIOCVHANGUP, 0]), Errno::EPERM);

        // Detach ctty temporarily: without ctty and without `CAP_SYS_ADMIN`, `TIOCSTI` returns `EPERM`.
        env.vfs.set_controlling_tty(env.fs_ctx, None).unwrap();
        assert_eq!(env.err("ioctl", &[peer, TIOCSTI, z_ptr]), Errno::EPERM);

        // Restore `CAP_SYS_ADMIN`: `TIOCSTI` succeeds even without ctty.
        env.tasks.set_caps(env._task, orig_caps).unwrap();
        env.ok("ioctl", &[peer, TIOCSTI, z_ptr]);
        env.ok("ioctl", &[peer, TIOCSTI, nl_ptr]);
        let n = env.ok("read", &[peer, rbuf, 16]) as usize;
        assert_eq!(&env.read(rbuf, n), b"Z\n");

        // Re-attach as ctty, stop group, then `TIOCVHANGUP`: hangs up PTY, clears ctty,
        // sends `SIGHUP` + `SIGCONT`, and causes slave read=0 / write=EIO.
        env.ok("ioctl", &[peer, TIOCSCTTY, 1]);
        env.tasks
            .notify_group_stopped(env.thread_group, SIGTSTP, &env.thread);
        assert!(env.tasks.is_group_stopped(env.thread_group));
        env.ok("ioctl", &[peer, TIOCVHANGUP, 0]);
        assert!(env.vfs.controlling_tty(env.fs_ctx).unwrap().is_none());
        assert!(!env.tasks.is_group_stopped(env.thread_group));
        let pending = env
            .tasks
            .pending_signals(env.owner.as_ref().unwrap(), &env.thread);
        assert!(pending.contains(SIGHUP));
        // `SIGCONT` cleared the stop (not left pending when already handled).
        let _ = SIGCONT;

        // `TIOCGPGRP` on hung-up/disassociated slave returns `ENOTTY`.
        let pgrp_ptr = env.alloc(4);
        assert_eq!(
            env.err("ioctl", &[peer, TIOCGPGRP, pgrp_ptr]),
            Errno::ENOTTY
        );
        // Slave read returns EOF (0) and write returns EIO.
        assert_eq!(env.ok("read", &[peer, rbuf, 16]), 0);
        assert_eq!(env.err("write", &[peer, z_ptr, 1]), Errno::EIO);

        env.ok("close", &[peer]);
        env.ok("close", &[master]);
    });
}

/// Issue #554: `session_clear_tty` clears `ctty` across all sibling processes in a
/// session when `TIOCSCTTY(1)` steals the terminal from another session or when
/// the session leader exits (which also delivers `SIGHUP` + `SIGCONT` to the
/// foreground process group).
#[test]
fn tty_followups_session_clear_tty_on_steal_and_exit() {
    use rvisor_kernel_abi::signal::{SIGHUP, SIGTSTP};
    use rvisor_kernel_fs::{TIOCGPGRP, TIOCGPTPEER, TIOCSCTTY, TIOCSPTLCK};
    use rvisor_kernel_task::ForkOptions;

    each_arch(|env| {
        let _ = env.tasks.swap_fs_context(env._task, env.fs_ctx);

        // Open and unlock a PTY master + slave peer.
        let ptmx = env.cstr("/dev/ptmx");
        let master = env.ok("openat", &[AT_FDCWD, ptmx, O_RDWR | O_NONBLOCK, 0]);
        let zero_ptr = env.put(&0i32.to_le_bytes());
        env.ok("ioctl", &[master, TIOCSPTLCK, zero_ptr]);
        let slave = env.ok("ioctl", &[master, TIOCGPTPEER, O_RDWR | O_NONBLOCK]);
        let (pty_id, _) = env
            .vfs
            .pty_of_fd(&env.thread, &env.fds, slave as u32)
            .unwrap();

        // Fork session 1 leader (`s1_leader`) and sibling (`s1_sibling`), both in session 1
        // with cloned `FsContext`s attached to `pty_id`.
        let s1_leader_fc = env
            .vfs
            .fs_contexts()
            .clone_context(&env.thread, env.vfs.mounts(), env.fs_ctx)
            .unwrap();
        let s1_leader = env
            .tasks
            .fork_process(
                env.owner.as_ref().unwrap(),
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: env.as_handle,
                        fs_context: s1_leader_fc,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        let s1_sid = env.tasks.set_sid(s1_leader.thread_group).unwrap();
        env.vfs
            .pty_registry()
            .set_session(pty_id, s1_sid, s1_sid as i32)
            .unwrap();
        env.vfs
            .set_controlling_tty(s1_leader_fc, Some(pty_id))
            .unwrap();

        let s1_sibling_fc = env
            .vfs
            .fs_contexts()
            .clone_context(&env.thread, env.vfs.mounts(), s1_leader_fc)
            .unwrap();
        let s1_sibling = env
            .tasks
            .fork_process(
                &s1_leader.owner,
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: env.as_handle,
                        fs_context: s1_sibling_fc,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        assert_eq!(
            env.vfs.controlling_tty(s1_sibling_fc).unwrap(),
            Some(pty_id)
        );

        // 1. Steal via `TIOCSCTTY(1)` from `init` (different session, root with `CAP_SYS_ADMIN`).
        //    First clear `init`'s ctty so `TIOCSCTTY(1)` is allowed to acquire `pty_id`.
        env.vfs.set_controlling_tty(env.fs_ctx, None).unwrap();
        env.ok("ioctl", &[slave, TIOCSCTTY, 1]);

        // Sibling in old session 1 must have its `ctty` cleared!
        assert_eq!(env.vfs.controlling_tty(s1_leader_fc).unwrap(), None);
        assert_eq!(env.vfs.controlling_tty(s1_sibling_fc).unwrap(), None);
        // Opening `/dev/tty` with `s1_sibling_fc` now fails with `ENXIO`.
        assert_eq!(
            env.vfs.open(
                &env.thread,
                s1_sibling_fc,
                &env.fds,
                b"/dev/tty",
                rvisor_kernel_fs::OpenFlags::RDWR,
                0
            ),
            Err(Errno::ENXIO)
        );
        // `TIOCGPGRP` on `slave` from a task without ctty fails with `ENOTTY`.
        let saved_fc = env.fs_ctx;
        env.fs_ctx = s1_sibling_fc;
        let pgrp_ptr = env.alloc(4);
        assert_eq!(
            env.err("ioctl", &[slave, TIOCGPGRP, pgrp_ptr]),
            Errno::ENOTTY
        );
        env.fs_ctx = saved_fc;

        // 2. Re-attach `pty_id` to session 1, put `s1_sibling` in a job-control stop,
        //    and simulate session leader exit (`disassociate` + `session_clear_tty`):
        //    `s1_sibling` must receive `SIGHUP` + `SIGCONT` AND lose its ctty!
        env.vfs
            .pty_registry()
            .set_session(pty_id, s1_sid, s1_sid as i32)
            .unwrap();
        env.vfs
            .set_controlling_tty(s1_leader_fc, Some(pty_id))
            .unwrap();
        env.vfs
            .set_controlling_tty(s1_sibling_fc, Some(pty_id))
            .unwrap();
        env.tasks
            .notify_group_stopped(s1_sibling.thread_group, SIGTSTP, &env.thread);
        assert!(env.tasks.is_group_stopped(s1_sibling.thread_group));

        env.vfs
            .pty_registry()
            .disassociate(pty_id, true, &env.thread);
        env.vfs.session_clear_tty(s1_sid, Some(pty_id), &env.thread);

        assert_eq!(env.vfs.controlling_tty(s1_sibling_fc).unwrap(), None);
        assert!(!env.tasks.is_group_stopped(s1_sibling.thread_group));
        assert!(
            env.tasks
                .pending_signals(&s1_sibling.owner, &env.thread)
                .contains(SIGHUP)
        );

        env.tasks.exit_task(s1_sibling.owner, 0, &env.thread);
        env.tasks.exit_task(s1_leader.owner, 0, &env.thread);
        env.vfs.unpin_fs_context(&env.thread, s1_sibling_fc);
        env.vfs.unpin_fs_context(&env.thread, s1_leader_fc);
        env.ok("close", &[slave]);
        env.ok("close", &[master]);
    });
}

#[test]
fn madvise_dontfork_and_dofork_via_syscall() {
    const MADV_DONTFORK: u64 = 10;
    const MADV_DOFORK: u64 = 11;
    each_arch(|env| {
        let SyscallOutcome::Return(va) = mmap(
            env,
            2 * PAGE,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1i64 as u64,
            0,
        ) else {
            panic!("anon mmap");
        };
        env.write(va, &[0xA1; 16]);
        env.write(va + PAGE, &[0xB2; 16]);

        assert_eq!(env.ok("madvise", &[va + PAGE, PAGE, MADV_DONTFORK]), 0);
        let child = env.mm.fork_cow(&env.thread, env.as_handle).unwrap();
        let mut buf = [0u8; 16];
        env.mm.copy_in(child, va, &mut buf).unwrap();
        assert_eq!(buf, [0xA1; 16]);
        assert_eq!(
            env.mm.handle_fault(child, va + PAGE, Access::READ),
            Err(FaultError::map_error(va + PAGE))
        );
        assert_eq!(env.read(va + PAGE, 16), vec![0xB2; 16]);
        env.mm.destroy_address_space(&env.thread, child).unwrap();

        assert_eq!(env.ok("madvise", &[va + PAGE, PAGE, MADV_DOFORK]), 0);
        let child2 = env.mm.fork_cow(&env.thread, env.as_handle).unwrap();
        env.mm.copy_in(child2, va + PAGE, &mut buf).unwrap();
        assert_eq!(buf, [0xB2; 16]);
        env.mm.destroy_address_space(&env.thread, child2).unwrap();
    });
}
