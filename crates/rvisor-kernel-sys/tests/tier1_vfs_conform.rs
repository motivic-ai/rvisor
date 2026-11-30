#![forbid(unsafe_code)]

//! Dual-arch (`Arm64` + `X86_64`) regression tests for Phase 2 Step 5 (Tier 1 `vfs-proc`
//! conformance wave 1: `mkdir_test`, `rename_test`, `dup_test`, `unlink_test`, `stat_test`,
//! `open_test`):
//! - DAC permission checks (`CAP_DAC_OVERRIDE`, `CAP_DAC_READ_SEARCH`) across `mkdirat`,
//!   `openat` (`O_CREAT`, `O_TRUNC`, `O_PATH`), `unlinkat`, `renameat2`, `newfstatat`, `chdir`.
//! - `renameat2` on read-only `/sys` (`.`/`..` -> `EBUSY` / `EEXIST` with `RENAME_NOREPLACE`,
//!   same-dentry no-op -> `0`).
//! - Unlinked-directory parent pin preservation for `chdir("/proc/self/fd/<fd>/..")`.
//! - `/proc/sys/fs/nr_open` sysctl + `RLIMIT_NOFILE` + high-FD `dup3`.
//! - `chown`/`fchown` and `truncate`/`ftruncate` (`CAP_FSETID`) setuid/setgid clearing.

mod common;

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{
    FdTable, MemFs, MountFlags, ProcFs, ProcFsConfig, SysFs, SysFsConfig, TmpFs, TmpFsConfig, Vfs,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_sys::{
    SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64, dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{
    CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FSETID, CAP_FULL_SET, RLIMIT_NOFILE, SpawnedTask,
    TaskHandleSet, TaskTables,
};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;
const SCRATCH_LEN: u64 = 32 * PAGE;

const AT_FDCWD: u64 = -100i64 as u64;
const AT_REMOVEDIR: u64 = 0x200;
const O_RDONLY: u64 = 0;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_TRUNC: u64 = 0o1000;
const O_PATH: u64 = 0o10000000;
const RENAME_NOREPLACE: u64 = 1;
const PROT_READ: u32 = 1;
const PROT_WRITE: u32 = 2;
const MAP_PRIVATE: u32 = 2;
const MAP_ANONYMOUS: u32 = 0x20;
const CAP_V3: u32 = 0x2008_0522;

const fn o_directory(arch: ArchKind) -> u64 {
    match arch {
        ArchKind::Arm64 => 0o40000,
        ArchKind::X86_64 => 0o200000,
    }
}

struct TestPlatform {
    arch: ArchKind,
    next_space: AtomicU64,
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

    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn protect(&self, _space: SpaceId, _at: GuestRange, _prot: Prot) -> Result<(), PlatformError> {
        Ok(())
    }

    fn unmap(&self, _space: SpaceId, _at: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }

    fn run(&self, _: VcpuId, _: SpaceId, _: &mut PlatformRegs) -> Result<Exit, PlatformError> {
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

struct Env {
    arch: ArchKind,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    _tmp: TmpFs,
    _proc: ProcFs,
    _sys: SysFs,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    thread: RegisteredThread,
    as_handle: Handle<AddressSpace>,
    thread_group: Handle<ThreadGroup>,
    owner: Option<PrivateOwner<Task>>,
    deferred: DeferredList,
    bump: Cell<u64>,
    scratch: u64,
    _quiescence: Arc<QuiescenceDomain>,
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
                Arc::new(TestPlatform {
                    arch,
                    next_space: AtomicU64::new(1),
                }),
                MmConfig::default(),
            )
            .expect("MmManager"),
        );
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).expect("Vfs");
        let thread = quiescence.register();
        let root = MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
        for dir in [&b"/tmp"[..], b"/proc", b"/sys"] {
            vfs.mkdir(&thread, fs_ctx, dir, 0o755).unwrap();
        }
        let tmp = vfs
            .mount_tmpfs(&thread, fs_ctx, b"/tmp", TmpFsConfig::default())
            .unwrap();
        let arch_cfg = match arch {
            ArchKind::Arm64 => rvisor_kernel_fs::ProcArch::Aarch64,
            ArchKind::X86_64 => rvisor_kernel_fs::ProcArch::X86_64,
        };
        let proc = vfs
            .mount_procfs(
                &thread,
                fs_ctx,
                b"/proc",
                ProcFsConfig {
                    arch: arch_cfg,
                    ..ProcFsConfig::default()
                },
            )
            .unwrap();
        let sys_fs = vfs
            .mount_sysfs(&thread, fs_ctx, b"/sys", SysFsConfig::default())
            .unwrap();

        let as_handle = mm.create_address_space(&thread).unwrap();
        let scratch = mm
            .mmap_anonymous_abi(
                &thread,
                as_handle,
                0,
                SCRATCH_LEN,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        let SpawnedTask {
            thread_group,
            owner,
            tgid,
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
        let fds = FdTable::with_default_limit();
        proc.process_registry()
            .unwrap()
            .set_fd_table(tgid, Arc::clone(&fds));

        Self {
            arch,
            tasks,
            mm,
            vfs,
            _root: root,
            _tmp: tmp,
            _proc: proc,
            _sys: sys_fs,
            fs_ctx,
            fds,
            thread,
            as_handle,
            thread_group,
            owner: Some(owner),
            deferred: DeferredList::new(),
            bump: Cell::new(scratch),
            scratch,
            _quiescence: quiescence,
        }
    }

    fn alloc(&self, len: u64) -> u64 {
        let cur = (self.bump.get() + 7) & !7;
        assert!(cur + len <= self.scratch + SCRATCH_LEN);
        self.bump.set(cur + len);
        cur
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) {
        self.mm.copy_out(self.as_handle, addr, data).unwrap();
    }

    fn read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        self.mm.copy_in(self.as_handle, addr, &mut buf).unwrap();
        buf
    }

    fn cstr(&self, s: &[u8]) -> u64 {
        let addr = self.alloc((s.len() + 1) as u64);
        let mut buf = Vec::with_capacity(s.len() + 1);
        buf.extend_from_slice(s);
        buf.push(0);
        self.write_bytes(addr, &buf);
        addr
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
        let owner = self.owner.as_mut().expect("owner");
        let mut ctx = SyscallCtx {
            mm: &*self.mm,
            tasks: &self.tasks,
            owner,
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
            other => panic!("arch={:?} {name} expected Return, got {other:?}", self.arch),
        }
    }

    #[track_caller]
    fn err(&mut self, name: &str, a: &[u64]) -> Errno {
        match self.call(name, a) {
            SyscallOutcome::Error(e) => e,
            other => panic!("arch={:?} {name} expected Error, got {other:?}", self.arch),
        }
    }

    fn set_effective_caps(&mut self, effective: u64) {
        let hdr = self.alloc(8);
        let data = self.alloc(24);
        let mut hbuf = [0u8; 8];
        hbuf[0..4].copy_from_slice(&CAP_V3.to_le_bytes());
        self.write_bytes(hdr, &hbuf);

        let mut dbuf = [0u8; 24];
        for i in 0..2 {
            let shift = 32 * i;
            let at = i * 12;
            dbuf[at..at + 4].copy_from_slice(&((effective >> shift) as u32).to_le_bytes());
            dbuf[at + 4..at + 8].copy_from_slice(&((CAP_FULL_SET >> shift) as u32).to_le_bytes());
            dbuf[at + 8..at + 12].copy_from_slice(&0u32.to_le_bytes());
        }
        self.write_bytes(data, &dbuf);
        assert_eq!(self.ok("capset", &[hdr, data]), 0);
    }

    fn stat_mode(&mut self, path: &[u8]) -> Result<u32, Errno> {
        let p = self.cstr(path);
        let buf = self.alloc(160);
        match self.call("newfstatat", &[AT_FDCWD, p, buf, 0]) {
            SyscallOutcome::Return(0) => {
                let raw = self.read_bytes(buf, 144);
                let off = match self.arch {
                    ArchKind::Arm64 => 16,
                    ArchKind::X86_64 => 24,
                };
                Ok(u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()))
            }
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("unexpected stat outcome: {other:?}"),
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.vfs.unpin_fs_context(&self.thread, self.fs_ctx);
    }
}

#[test]
fn mkdir_dac_permissions_both_arches() {
    for arch in ARCHES {
        let mut e = Env::new(arch);

        let dir = e.cstr(b"/tmp/ro_dir");
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, dir, 0o555]), 0);

        let dropped = CAP_FULL_SET & !((1 << CAP_DAC_OVERRIDE) | (1 << CAP_DAC_READ_SEARCH));
        e.set_effective_caps(dropped);

        let sub = e.cstr(b"/tmp/ro_dir/sub");
        assert_eq!(e.err("mkdirat", &[AT_FDCWD, sub, 0o777]), Errno::EACCES);
        let file = e.cstr(b"/tmp/ro_dir/file");
        assert_eq!(
            e.err("openat", &[AT_FDCWD, file, O_RDWR | O_CREAT, 0o666]),
            Errno::EACCES
        );

        let parent = e.cstr(b"/tmp/exist_parent");
        let child = e.cstr(b"/tmp/exist_parent/foo");
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, parent, 0o777]), 0);
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, child, 0o777]), 0);

        for (mode, expected) in [
            (0o000, Errno::EACCES),
            (0o100, Errno::EEXIST),
            (0o200, Errno::EACCES),
            (0o300, Errno::EEXIST),
            (0o400, Errno::EACCES),
            (0o500, Errno::EEXIST),
            (0o600, Errno::EACCES),
            (0o700, Errno::EEXIST),
        ] {
            assert_eq!(e.ok("fchmodat", &[AT_FDCWD, parent, mode, 0]), 0);
            assert_eq!(
                e.err("mkdirat", &[AT_FDCWD, child, 0o777]),
                expected,
                "arch={arch:?} mode={mode:#o}"
            );
        }
    }
}

#[test]
fn rename_dac_and_sysfs_both_arches() {
    for arch in ARCHES {
        let mut e = Env::new(arch);

        // Sysfs `.` / `..` -> EBUSY (not EROFS); same-dentry no-op -> 0.
        let sys_online = e.cstr(b"/sys/devices/system/cpu/online");
        let sys_dot = e.cstr(b"/sys/.");
        let sys_dotdot = e.cstr(b"/sys/..");
        let sys_devices = e.cstr(b"/sys/devices");
        assert_eq!(
            e.err("renameat2", &[AT_FDCWD, sys_online, AT_FDCWD, sys_dot, 0]),
            Errno::EBUSY
        );
        assert_eq!(
            e.err(
                "renameat2",
                &[AT_FDCWD, sys_online, AT_FDCWD, sys_dotdot, 0]
            ),
            Errno::EBUSY
        );
        assert_eq!(
            e.ok(
                "renameat2",
                &[AT_FDCWD, sys_online, AT_FDCWD, sys_online, 0]
            ),
            0
        );
        assert_eq!(
            e.ok(
                "renameat2",
                &[AT_FDCWD, sys_devices, AT_FDCWD, sys_devices, 0]
            ),
            0
        );

        // RENAME_NOREPLACE onto `/path/.` -> EEXIST (not EBUSY).
        let d1 = e.cstr(b"/tmp/rn_d1");
        let d2 = e.cstr(b"/tmp/rn_d2");
        let d2_dot = e.cstr(b"/tmp/rn_d2/.");
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, d1, 0o755]), 0);
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, d2, 0o755]), 0);
        assert_eq!(
            e.err(
                "renameat2",
                &[AT_FDCWD, d1, AT_FDCWD, d2_dot, RENAME_NOREPLACE]
            ),
            Errno::EEXIST
        );

        // DAC checks on old/new parents.
        let f1 = e.cstr(b"/tmp/rn_d1/f1");
        let fd = e.ok("openat", &[AT_FDCWD, f1, O_RDWR | O_CREAT, 0o644]);
        assert_eq!(e.ok("close", &[fd]), 0);
        let f2 = e.cstr(b"/tmp/rn_d2/f2");

        let dropped = CAP_FULL_SET & !((1 << CAP_DAC_OVERRIDE) | (1 << CAP_DAC_READ_SEARCH));
        e.set_effective_caps(dropped);

        assert_eq!(e.ok("fchmodat", &[AT_FDCWD, d1, 0o555, 0]), 0);
        assert_eq!(
            e.err("renameat2", &[AT_FDCWD, f1, AT_FDCWD, f2, 0]),
            Errno::EACCES
        );

        assert_eq!(e.ok("fchmodat", &[AT_FDCWD, d1, 0o755, 0]), 0);
        assert_eq!(e.ok("fchmodat", &[AT_FDCWD, d2, 0o555, 0]), 0);
        assert_eq!(
            e.err("renameat2", &[AT_FDCWD, f1, AT_FDCWD, f2, 0]),
            Errno::EACCES
        );

        assert_eq!(e.ok("fchmodat", &[AT_FDCWD, d2, 0o400, 0]), 0);
        let missing = e.cstr(b"/tmp/rn_d2/missing");
        let dest = e.cstr(b"/tmp/rn_d2/dest");
        assert_eq!(
            e.err("renameat2", &[AT_FDCWD, missing, AT_FDCWD, dest, 0]),
            Errno::EACCES
        );
    }
}

#[test]
fn unlink_dac_and_proc_self_fd_deleted_parent_both_arches() {
    for arch in ARCHES {
        let mut e = Env::new(arch);

        // 1. Deleted parent + chdir("/proc/self/fd/<fd>/..").
        let outer = e.cstr(b"/tmp/outer");
        let inner = e.cstr(b"/tmp/outer/inner");
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, outer, 0o755]), 0);
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, inner, 0o755]), 0);
        let dir_fd = e.ok(
            "openat",
            &[AT_FDCWD, inner, O_RDONLY | o_directory(arch), 0],
        );
        assert_eq!(e.ok("unlinkat", &[AT_FDCWD, inner, AT_REMOVEDIR]), 0);
        assert_eq!(e.ok("unlinkat", &[AT_FDCWD, outer, AT_REMOVEDIR]), 0);

        let proc_dotdot = format!("/proc/self/fd/{dir_fd}/..");
        let proc_ptr = e.cstr(proc_dotdot.as_bytes());
        assert_eq!(e.ok("chdir", &[proc_ptr]), 0);
        assert_eq!(e.ok("close", &[dir_fd]), 0);
        let root_ptr = e.cstr(b"/");
        assert_eq!(e.ok("chdir", &[root_ptr]), 0);

        // 2. Degraded parent permissions -> EACCES on stat and unlinkat.
        let pdir = e.cstr(b"/tmp/pdir");
        let pfile = e.cstr(b"/tmp/pdir/f");
        assert_eq!(e.ok("mkdirat", &[AT_FDCWD, pdir, 0o755]), 0);
        let fd = e.ok("openat", &[AT_FDCWD, pfile, O_RDWR | O_CREAT, 0o644]);
        assert_eq!(e.ok("close", &[fd]), 0);

        let dropped = CAP_FULL_SET & !((1 << CAP_DAC_OVERRIDE) | (1 << CAP_DAC_READ_SEARCH));
        e.set_effective_caps(dropped);
        assert_eq!(e.ok("fchmodat", &[AT_FDCWD, pdir, 0o000, 0]), 0);

        assert_eq!(e.stat_mode(b"/tmp/pdir/f"), Err(Errno::EACCES));
        assert_eq!(e.stat_mode(b"/tmp/pdir/missing"), Err(Errno::EACCES));
        assert_eq!(e.err("unlinkat", &[AT_FDCWD, pfile, 0]), Errno::EACCES);
        let missing = e.cstr(b"/tmp/pdir/missing");
        assert_eq!(e.err("unlinkat", &[AT_FDCWD, missing, 0]), Errno::EACCES);
    }
}

#[test]
fn open_dac_permissions_both_arches() {
    for arch in ARCHES {
        let mut e = Env::new(arch);

        // O_RDONLY | O_TRUNC on 0440 without CAP_DAC_OVERRIDE (CAP_DAC_READ_SEARCH kept) -> EACCES.
        let p1 = e.cstr(b"/tmp/ro_trunc");
        let fd = e.ok("openat", &[AT_FDCWD, p1, O_RDWR | O_CREAT, 0o440]);
        assert_eq!(e.ok("close", &[fd]), 0);

        e.set_effective_caps(CAP_FULL_SET & !(1 << CAP_DAC_OVERRIDE));
        assert_eq!(
            e.err("openat", &[AT_FDCWD, p1, O_RDONLY | O_TRUNC, 0]),
            Errno::EACCES
        );
        let fd_ro = e.ok("openat", &[AT_FDCWD, p1, O_RDONLY, 0]);
        assert_eq!(e.ok("close", &[fd_ro]), 0);

        // Drop both CAP_DAC_OVERRIDE and CAP_DAC_READ_SEARCH.
        e.set_effective_caps(
            CAP_FULL_SET & !((1 << CAP_DAC_OVERRIDE) | (1 << CAP_DAC_READ_SEARCH)),
        );
        let p2 = e.cstr(b"/tmp/strange_055");
        let fd_new = e.ok(
            "openat",
            &[AT_FDCWD, p2, O_CREAT | O_TRUNC | O_WRONLY, 0o055],
        );
        assert_eq!(e.ok("close", &[fd_new]), 0);
        assert_eq!(e.err("openat", &[AT_FDCWD, p2, O_RDONLY, 0]), Errno::EACCES);
        let fd_path = e.ok("openat", &[AT_FDCWD, p2, O_PATH, 0]);
        assert_eq!(e.ok("close", &[fd_path]), 0);
        assert_eq!(e.ok("fchmodat", &[AT_FDCWD, p2, 0o755, 0]), 0);
        let fd_rw = e.ok("openat", &[AT_FDCWD, p2, O_RDWR, 0]);
        assert_eq!(e.ok("close", &[fd_rw]), 0);
    }
}

#[test]
fn dup_nr_open_sysctl_and_rlimit_both_arches() {
    for arch in ARCHES {
        let mut e = Env::new(arch);

        let path = e.cstr(b"/proc/sys/fs/nr_open");
        let rfd = e.ok("openat", &[AT_FDCWD, path, O_RDONLY, 0]);
        let rbuf = e.alloc(32);
        let n = e.ok("read", &[rfd, rbuf, 32]) as usize;
        assert_eq!(e.read_bytes(rbuf, n), b"1048576\n");
        assert_eq!(e.ok("close", &[rfd]), 0);

        let target_nr_open: u64 = 1 << 22;
        let wfd = e.ok("openat", &[AT_FDCWD, path, O_WRONLY, 0]);
        let payload = format!("{target_nr_open}");
        let wbuf = e.alloc(payload.len() as u64);
        e.write_bytes(wbuf, payload.as_bytes());
        assert_eq!(
            e.ok("write", &[wfd, wbuf, payload.len() as u64]),
            payload.len() as u64
        );

        let rl_over = e.alloc(16);
        let mut rbuf_over = [0u8; 16];
        rbuf_over[0..8].copy_from_slice(&(target_nr_open + 1).to_le_bytes());
        rbuf_over[8..16].copy_from_slice(&(target_nr_open + 1).to_le_bytes());
        e.write_bytes(rl_over, &rbuf_over);
        assert_eq!(
            e.err("prlimit64", &[0, u64::from(RLIMIT_NOFILE), rl_over, 0]),
            Errno::EPERM
        );

        let rl_ok = e.alloc(16);
        let mut rbuf_ok = [0u8; 16];
        rbuf_ok[0..8].copy_from_slice(&target_nr_open.to_le_bytes());
        rbuf_ok[8..16].copy_from_slice(&target_nr_open.to_le_bytes());
        e.write_bytes(rl_ok, &rbuf_ok);
        assert_eq!(
            e.ok("prlimit64", &[0, u64::from(RLIMIT_NOFILE), rl_ok, 0]),
            0
        );

        assert_eq!(e.err("dup3", &[wfd, target_nr_open, 0]), Errno::EBADF);
        assert_eq!(
            e.ok("dup3", &[wfd, target_nr_open - 1, 0]),
            target_nr_open - 1
        );
        assert_eq!(e.ok("close", &[target_nr_open - 1]), 0);
        assert_eq!(e.ok("close", &[wfd]), 0);
    }
}

#[test]
fn stat_chown_and_truncate_clear_setuid_both_arches() {
    for arch in ARCHES {
        let mut e = Env::new(arch);

        let path_bytes = b"/tmp/suid_file";
        let path = e.cstr(path_bytes);
        let fd = e.ok("openat", &[AT_FDCWD, path, O_RDWR | O_CREAT, 0o644]);

        // 1. chown to current owner clears S_ISUID even with CAP_FSETID.
        assert_eq!(e.ok("fchmod", &[fd, 0o4755]), 0);
        assert_eq!(e.stat_mode(path_bytes).unwrap() & 0o7777, 0o4755);
        assert_eq!(e.ok("fchownat", &[AT_FDCWD, path, 0, 0, 0]), 0);
        assert_eq!(e.stat_mode(path_bytes).unwrap() & 0o7777, 0o0755);

        // 2. truncate leaves S_ISUID intact when caller holds CAP_FSETID.
        assert_eq!(e.ok("fchmod", &[fd, 0o4755]), 0);
        assert_eq!(e.ok("truncate", &[path, 1]), 0);
        assert_eq!(e.stat_mode(path_bytes).unwrap() & 0o7777, 0o4755);

        // 3. Dropping CAP_FSETID causes truncate and ftruncate to clear S_ISUID / S_ISGID.
        e.set_effective_caps(CAP_FULL_SET & !(1 << CAP_FSETID));
        assert_eq!(e.ok("truncate", &[path, 0]), 0);
        assert_eq!(e.stat_mode(path_bytes).unwrap() & 0o7777, 0o0755);

        assert_eq!(e.ok("fchmod", &[fd, 0o6755]), 0);
        assert_eq!(e.ok("ftruncate", &[fd, 0]), 0);
        assert_eq!(e.stat_mode(path_bytes).unwrap() & 0o7777, 0o0755);

        assert_eq!(e.ok("close", &[fd]), 0);
    }
}
