#![forbid(unsafe_code)]

//! Linux behaviour behind gVisor's `proc`, `clock_gettime`, `clock_nanosleep`, `wait`
//! and capability tests: `capget`/`capset`, CPU-time clocks and accounting,
//! `/proc/<pid>/{statm,fdinfo,comm,status}`, on both dispatch tables over a real
//! `Vfs` (MemFs root, `/tmp` TmpFs, `/proc` ProcFs) and `MmManager`.

mod common;

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
    CreateInodeSpec, FdTable, FileContentHost, FileKind, FileOpContext, FileOps, MemFs, MountFlags,
    OpenFlags, ProcFs, ProcFsConfig, TmpFs, TmpFsConfig, Vfs, major, minor,
};
use rvisor_kernel_mm::{MmConfig, MmManager};
use rvisor_kernel_sys::{
    GuestMm, GuestMmProcView, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64, sys,
};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{
    CAP_FULL_SET, ForkOptions, ItimerValue, SpawnedTask, TaskHandleSet, TaskTables,
    ThreadCloneOptions,
};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;
const SCRATCH_LEN: u64 = 64 * PAGE;
const AT_FDCWD: u64 = -100i64 as u64;
const O_RDONLY: u64 = 0;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const O_APPEND: u64 = 0o2000;
const O_CLOEXEC: u64 = 0o2000000;
const PROT_READ: u64 = 1;
const PROT_WRITE: u64 = 2;
const MAP_PRIVATE: u64 = 2;
const MAP_ANONYMOUS: u64 = 0x20;
const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;

const CLOCK_MONOTONIC: u64 = 1;
const CLOCK_PROCESS_CPUTIME_ID: u64 = 2;
const CLOCK_THREAD_CPUTIME_ID: u64 = 3;
const CPUCLOCK_PROF: i32 = 0;
const CPUCLOCK_SCHED: i32 = 2;
const RUSAGE_SELF: u64 = 0;
const RUSAGE_CHILDREN: u64 = -1i64 as u64;
const RUSAGE_THREAD: u64 = 1;

const CAP_V1: u32 = 0x1998_0330;
const CAP_V3: u32 = 0x2008_0522;
const CAP_DAC_OVERRIDE: u32 = 1;

/// Linux `MAKE_PROCESS_CPUCLOCK`.
fn process_cpuclock(pid: u32, which: i32) -> u64 {
    (((!(pid as i32)) << 3) | which) as i64 as u64
}

/// Linux `MAKE_THREAD_CPUCLOCK`.
fn thread_cpuclock(tid: u32, which: i32) -> u64 {
    (((!(tid as i32)) << 3) | which | 4) as i64 as u64
}

fn spin_for(d: Duration) {
    let end = Instant::now() + d;
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

// ============================================================================
// Minimal dual-arch Platform: bookkeeping only (guest memory lives in ExtentPool).
// ============================================================================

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
            device_mapping: true,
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

// ============================================================================
// Environment
// ============================================================================

struct Env {
    arch: ArchKind,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<TestPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    _tmp: TmpFs,
    _proc: ProcFs,
    fs_ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    thread: RegisteredThread,
    as_handle: Handle<AddressSpace>,
    thread_group: Handle<ThreadGroup>,
    task: Handle<Task>,
    tid: u32,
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
        let vfs = Vfs::with_content_host(
            Arc::clone(&tasks),
            Arc::clone(&mm) as Arc<dyn FileContentHost>,
        )
        .expect("Vfs");
        let mm_dyn: Arc<dyn GuestMm> = Arc::clone(&mm) as _;
        vfs.set_proc_memory(Arc::new(GuestMmProcView(Arc::downgrade(&mm_dyn))));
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
        for dir in [&b"/tmp"[..], b"/proc"] {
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
            tid,
            tgid,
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
            fs_ctx,
            fds,
            thread,
            as_handle,
            thread_group,
            task,
            tid,
            owner: Some(owner),
            deferred: DeferredList::new(),
            bump: Cell::new(scratch),
            scratch,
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

    fn call_as(
        &mut self,
        owner: Option<(&mut PrivateOwner<Task>, Handle<ThreadGroup>)>,
        name: &str,
        a: &[u64],
    ) -> SyscallOutcome {
        let nr = self.nr(name);
        let mut args = [0u64; 6];
        args[..a.len()].copy_from_slice(a);
        let (owner, thread_group) = match owner {
            Some(o) => o,
            None => (self.owner.as_mut().expect("owner"), self.thread_group),
        };
        let mut ctx = SyscallCtx {
            mm: &*self.mm,
            tasks: &self.tasks,
            owner,
            thread_group,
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

    fn call(&mut self, name: &str, a: &[u64]) -> SyscallOutcome {
        self.call_as(None, name, a)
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

    fn open(&mut self, path: &str, flags: u64) -> u64 {
        let p = self.cstr(path);
        self.ok("openat", &[AT_FDCWD, p, flags, 0o644])
    }

    fn open_err(&mut self, path: &str, flags: u64) -> Errno {
        let p = self.cstr(path);
        self.err("openat", &[AT_FDCWD, p, flags, 0])
    }

    fn read_fd(&mut self, fd: u64, len: usize) -> Vec<u8> {
        let buf = self.alloc(len as u64);
        let n = self.ok("read", &[fd, buf, len as u64]) as usize;
        self.read(buf, n)
    }

    fn write_fd(&mut self, fd: u64, data: &[u8]) -> u64 {
        let buf = self.put(data);
        self.ok("write", &[fd, buf, data.len() as u64])
    }

    fn contents(&mut self, path: &str) -> String {
        let fd = self.open(path, O_RDONLY);
        let data = self.read_fd(fd, 8192);
        self.ok("close", &[fd]);
        String::from_utf8(data).unwrap()
    }

    fn readlink(&mut self, path: &str) -> Result<String, Errno> {
        let p = self.cstr(path);
        let buf = self.alloc(256);
        match self.call("readlinkat", &[AT_FDCWD, p, buf, 256]) {
            SyscallOutcome::Return(n) => Ok(String::from_utf8(self.read(buf, n as usize)).unwrap()),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("readlinkat: {other:?}"),
        }
    }

    /// `st_mode` of `path` without following a final symlink.
    fn lstat_mode(&mut self, path: &str) -> Result<u32, Errno> {
        let p = self.cstr(path);
        let buf = self.alloc(256);
        match self.call("newfstatat", &[AT_FDCWD, p, buf, 0x100]) {
            SyscallOutcome::Return(_) => Ok(match self.arch {
                ArchKind::Arm64 => self.u32_at(buf + 16),
                ArchKind::X86_64 => self.u32_at(buf + 24),
            }),
            SyscallOutcome::Error(e) => Err(e),
            other => panic!("newfstatat: {other:?}"),
        }
    }

    fn list_dir(&mut self, path: &str) -> Vec<String> {
        let o_directory = match self.arch {
            ArchKind::Arm64 => 0o40000,
            ArchKind::X86_64 => 0o200000,
        };
        let fd = self.open(path, O_RDONLY | o_directory);
        let buf = self.alloc(8192);
        let mut names = Vec::new();
        loop {
            let n = self.ok("getdents64", &[fd, buf, 8192]) as usize;
            if n == 0 {
                break;
            }
            let data = self.read(buf, n);
            let mut off = 0;
            while off < n {
                let reclen = u16::from_le_bytes([data[off + 16], data[off + 17]]) as usize;
                let name = &data[off + 19..off + reclen];
                let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                let name = String::from_utf8(name[..end].to_vec()).unwrap();
                if name != "." && name != ".." {
                    names.push(name);
                }
                off += reclen;
            }
        }
        self.ok("close", &[fd]);
        names.sort();
        names
    }

    fn clock_nanos(&mut self, clock: u64) -> u64 {
        let ts = self.alloc(16);
        self.ok("clock_gettime", &[clock, ts]);
        self.u64_at(ts) * 1_000_000_000 + self.u64_at(ts + 8)
    }

    fn status_field(&mut self, field: &str) -> String {
        let status = self.contents("/proc/self/status");
        status
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{field}:\t")))
            .unwrap_or_else(|| panic!("no {field} in {status}"))
            .to_string()
    }
}

// ============================================================================
// capget / capset
// ============================================================================

fn capget(env: &mut Env, version: u32, pid: i32, words: usize) -> Result<Vec<u32>, Errno> {
    let hdr = env.alloc(8);
    env.write(hdr, &version.to_le_bytes());
    env.write(hdr + 4, &pid.to_le_bytes());
    let data = env.alloc(24);
    env.write(data, &[0xAA; 24]);
    match env.call("capget", &[hdr, data]) {
        SyscallOutcome::Return(0) => Ok((0..words * 3)
            .map(|i| env.u32_at(data + 4 * i as u64))
            .collect()),
        SyscallOutcome::Error(e) => Err(e),
        other => panic!("capget: {other:?}"),
    }
}

fn capset(env: &mut Env, pid: i32, eff: u64, perm: u64, inh: u64) -> Result<(), Errno> {
    let hdr = env.alloc(8);
    env.write(hdr, &CAP_V3.to_le_bytes());
    env.write(hdr + 4, &pid.to_le_bytes());
    let mut d = Vec::new();
    for shift in [0, 32] {
        for set in [eff, perm, inh] {
            d.extend_from_slice(&((set >> shift) as u32).to_le_bytes());
        }
    }
    let data = env.put(&d);
    match env.call("capset", &[hdr, data]) {
        SyscallOutcome::Return(0) => Ok(()),
        SyscallOutcome::Error(e) => Err(e),
        other => panic!("capset: {other:?}"),
    }
}

#[test]
fn capget_reports_full_root_sets_and_validates_the_header() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let full = [CAP_FULL_SET as u32, (CAP_FULL_SET >> 32) as u32];
        let words = capget(&mut env, CAP_V3, 0, 2).unwrap();
        assert_eq!(
            words,
            vec![full[0], full[0], 0, full[1], full[1], 0],
            "{arch:?}"
        );
        let tid = env.tid as i32;
        assert_eq!(capget(&mut env, CAP_V3, tid, 2).unwrap(), words);

        // Version 1 copies a single 32-bit struct and leaves the rest alone.
        let hdr = env.alloc(8);
        env.write(hdr, &CAP_V1.to_le_bytes());
        env.write(hdr + 4, &0i32.to_le_bytes());
        let data = env.alloc(24);
        env.write(data, &[0xAA; 24]);
        env.ok("capget", &[hdr, data]);
        assert_eq!(env.u32_at(data), full[0]);
        assert_eq!(env.u32_at(data + 12), 0xAAAA_AAAA);

        // An unknown version is answered with the preferred one: EINVAL with a data
        // pointer, success without one (how libcap probes).
        env.write(hdr, &0x1234u32.to_le_bytes());
        assert_eq!(env.err("capget", &[hdr, data]), Errno::EINVAL);
        assert_eq!(env.u32_at(hdr), CAP_V3);
        env.write(hdr, &0x1234u32.to_le_bytes());
        assert_eq!(env.ok("capget", &[hdr, 0]), 0);
        assert_eq!(env.u32_at(hdr), CAP_V3);

        assert_eq!(capget(&mut env, CAP_V3, -1, 2), Err(Errno::EINVAL));
        assert_eq!(capget(&mut env, CAP_V3, 4242, 2), Err(Errno::ESRCH));
        assert_eq!(env.err("capget", &[0x10, data]), Errno::EFAULT);

        assert_eq!(env.status_field("CapEff"), format!("{CAP_FULL_SET:016x}"));
        assert_eq!(env.status_field("CapInh"), "0000000000000000");
    }
}

#[test]
fn capset_drops_and_reraises_within_permitted_only() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let tid = env.tid as i32;
        let no_dac = CAP_FULL_SET & !(1 << CAP_DAC_OVERRIDE);

        capset(&mut env, 0, no_dac, CAP_FULL_SET, 0).unwrap();
        let w = capget(&mut env, CAP_V3, 0, 2).unwrap();
        assert_eq!(w[0], no_dac as u32, "{arch:?}");
        assert_eq!(w[1], CAP_FULL_SET as u32);
        assert_eq!(env.status_field("CapEff"), format!("{no_dac:016x}"));

        // Still permitted, so it can be raised again (pid == own tid is allowed).
        capset(&mut env, tid, CAP_FULL_SET, CAP_FULL_SET, 0).unwrap();
        // Effective must stay within permitted.
        assert_eq!(
            capset(&mut env, 0, CAP_FULL_SET, no_dac, 0),
            Err(Errno::EPERM)
        );
        // Dropping from permitted is permanent.
        capset(&mut env, 0, no_dac, no_dac, 0).unwrap();
        assert_eq!(
            capset(&mut env, 0, no_dac, CAP_FULL_SET, 0),
            Err(Errno::EPERM)
        );
        // Inheritable may grow within the bounding set while CAP_SETPCAP is effective.
        capset(&mut env, 0, no_dac, no_dac, 1 << CAP_DAC_OVERRIDE).unwrap();
        assert_eq!(
            env.status_field("CapInh"),
            format!("{:016x}", 1u64 << CAP_DAC_OVERRIDE)
        );
        // Another task's sets cannot be changed.
        assert_eq!(capset(&mut env, 4242, no_dac, no_dac, 0), Err(Errno::EPERM));
    }
}

#[test]
fn capabilities_are_inherited_by_threads_and_forks_and_reset_by_exec() {
    let mut env = Env::new(ArchKind::X86_64);
    let reduced = CAP_FULL_SET & !(1 << CAP_DAC_OVERRIDE);
    capset(&mut env, 0, reduced, reduced, 0).unwrap();

    let owner = env.owner.as_ref().unwrap();
    let t = env
        .tasks
        .clone_thread_with_options(owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    assert_eq!(env.tasks.caps(t.task).permitted, reduced);
    let f = env
        .tasks
        .fork_process(owner, ForkOptions::default(), &env.thread)
        .unwrap();
    assert_eq!(env.tasks.caps(f.task).effective, reduced);

    // A root execve refills permitted and effective from the bounding set.
    env.tasks.exec_caps(env.task);
    let after = env.tasks.caps(env.task);
    assert_eq!(
        (after.effective, after.permitted),
        (CAP_FULL_SET, CAP_FULL_SET)
    );

    env.tasks.exit_task(t.owner, 0, &env.thread);
    env.tasks.exit_task(f.owner, 0, &env.thread);
}

// ============================================================================
// CPU-time clocks and accounting
// ============================================================================

#[test]
fn thread_and_process_cpu_clocks_count_running_time_but_not_blocked_time() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        env.tasks.cpu_clock_start(env.task);
        let t0 = env.clock_nanos(CLOCK_THREAD_CPUTIME_ID);
        spin_for(Duration::from_millis(20));
        let t1 = env.clock_nanos(CLOCK_THREAD_CPUTIME_ID);
        assert!(
            t1 - t0 >= 20_000_000,
            "{arch:?}: thread clock advanced {}",
            t1 - t0
        );

        // A 100 ms sleep blocks the task, so its CPU clocks barely move.
        let req = env.put(
            &[0u8; 8]
                .iter()
                .chain(&100_000_000u64.to_le_bytes())
                .copied()
                .collect::<Vec<_>>(),
        );
        env.ok("nanosleep", &[req, 0]);
        let t2 = env.clock_nanos(CLOCK_THREAD_CPUTIME_ID);
        assert!(
            t2 - t1 < 50_000_000,
            "{arch:?}: blocked time counted: {}",
            t2 - t1
        );

        let p = env.clock_nanos(CLOCK_PROCESS_CPUTIME_ID);
        assert!(
            p >= t2,
            "{arch:?}: process clock {p} below thread clock {t2}"
        );

        // The dynamic ids name the same clocks.
        let tgid = env.tid;
        let by_pid = env.clock_nanos(process_cpuclock(tgid, CPUCLOCK_SCHED));
        let self_pid = env.clock_nanos(process_cpuclock(0, CPUCLOCK_SCHED));
        let by_tid = env.clock_nanos(thread_cpuclock(env.tid, CPUCLOCK_SCHED));
        assert!(by_pid >= p && self_pid >= p && by_tid >= t2, "{arch:?}");
    }
}

#[test]
fn process_cpu_clock_sums_live_and_exited_threads() {
    let mut env = Env::new(ArchKind::X86_64);
    env.tasks.cpu_clock_start(env.task);
    let start = env.clock_nanos(CLOCK_PROCESS_CPUTIME_ID);

    let owner = env.owner.as_ref().unwrap();
    let peer = env
        .tasks
        .clone_thread_with_options(owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    // A thread running in guest mode is counted while it runs, before it ever exits.
    env.tasks.cpu_clock_start(peer.task);
    env.tasks
        .in_user_mode(peer.task, || spin_for(Duration::from_millis(30)));
    let mid = env.clock_nanos(CLOCK_PROCESS_CPUTIME_ID);
    assert!(
        mid - start >= 60_000_000,
        "two running threads: {}",
        mid - start
    );
    let user = env.tasks.task_cpu_times(peer.task).user_ns;
    assert!(user >= 30_000_000, "user time {user}");

    let peer_tid = peer.tid;
    let peer_clock = env.clock_nanos(thread_cpuclock(peer_tid, CPUCLOCK_SCHED));
    assert!(peer_clock >= 30_000_000);

    env.tasks.exit_task(peer.owner, 0, &env.thread);
    let after_exit = env.clock_nanos(CLOCK_PROCESS_CPUTIME_ID);
    assert!(
        after_exit >= mid,
        "exited thread's time must stay: {after_exit} < {mid}"
    );
    // An exited thread's clock id no longer resolves.
    let ts = env.alloc(16);
    assert_eq!(
        env.err(
            "clock_gettime",
            &[thread_cpuclock(peer_tid, CPUCLOCK_SCHED), ts]
        ),
        Errno::EINVAL
    );
}

#[test]
fn cpu_clock_ids_are_validated_like_linux() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let ts = env.alloc(16);
        // CPUCLOCK_WHICH == 3 is the fd-clock encoding, not a CPU clock.
        assert_eq!(
            env.err("clock_gettime", &[process_cpuclock(0, 3), ts]),
            Errno::EINVAL
        );
        assert_eq!(
            env.err(
                "clock_gettime",
                &[process_cpuclock(4242, CPUCLOCK_SCHED), ts]
            ),
            Errno::EINVAL
        );
        assert_eq!(
            env.err("clock_getres", &[thread_cpuclock(4242, CPUCLOCK_SCHED), ts]),
            Errno::EINVAL
        );

        // A thread of another process is not a valid thread clock.
        let owner = env.owner.as_ref().unwrap();
        let child = env
            .tasks
            .fork_process(owner, ForkOptions::default(), &env.thread)
            .unwrap();
        assert_eq!(
            env.err(
                "clock_gettime",
                &[thread_cpuclock(child.tid, CPUCLOCK_SCHED), ts]
            ),
            Errno::EINVAL
        );
        env.ok(
            "clock_gettime",
            &[process_cpuclock(child.tgid, CPUCLOCK_SCHED), ts],
        );
        env.tasks.exit_task(child.owner, 0, &env.thread);

        env.ok("clock_getres", &[CLOCK_THREAD_CPUTIME_ID, ts]);
        assert_eq!((env.u64_at(ts), env.u64_at(ts + 8)), (0, 1), "{arch:?}");
        env.ok("clock_getres", &[process_cpuclock(0, CPUCLOCK_PROF), ts]);
        assert_eq!((env.u64_at(ts), env.u64_at(ts + 8)), (0, 4_000_000));
        assert_eq!(
            env.err("clock_gettime", &[-1i64 as u64 & 0xFFFF_FFFF, ts]),
            Errno::EINVAL
        );
    }
}

#[test]
fn clock_nanosleep_on_cpu_clocks() {
    let mut env = Env::new(ArchKind::X86_64);
    env.tasks.cpu_clock_start(env.task);
    let req = env.alloc(16);
    env.write(req, &0u64.to_le_bytes());
    env.write(req + 8, &30_000_000u64.to_le_bytes());

    // Sleeping on one's own thread clock could never end: EINVAL.
    assert_eq!(
        env.err("clock_nanosleep", &[CLOCK_THREAD_CPUTIME_ID, 0, req, 0]),
        Errno::EINVAL
    );
    assert_eq!(
        env.err(
            "clock_nanosleep",
            &[thread_cpuclock(env.tid, CPUCLOCK_SCHED), 0, req, 0]
        ),
        Errno::EINVAL
    );

    // The process clock advances because a sibling thread keeps running.
    let owner = env.owner.as_ref().unwrap();
    let peer = env
        .tasks
        .clone_thread_with_options(owner, ThreadCloneOptions::default(), &env.thread)
        .unwrap();
    env.tasks.cpu_clock_start(peer.task);
    let before = env.clock_nanos(CLOCK_PROCESS_CPUTIME_ID);
    let wall = Instant::now();
    env.ok("clock_nanosleep", &[CLOCK_PROCESS_CPUTIME_ID, 0, req, 0]);
    let after = env.clock_nanos(CLOCK_PROCESS_CPUTIME_ID);
    assert!(
        after - before >= 30_000_000,
        "process clock moved {}",
        after - before
    );
    assert!(wall.elapsed() < Duration::from_secs(5));

    // TIMER_ABSTIME with a target already reached returns at once.
    let abs = env.alloc(16);
    env.write(abs, &0u64.to_le_bytes());
    env.write(abs + 8, &1u64.to_le_bytes());
    env.ok("clock_nanosleep", &[CLOCK_PROCESS_CPUTIME_ID, 1, abs, 0]);
    env.tasks.exit_task(peer.owner, 0, &env.thread);
}

fn rusage_nanos(env: &Env, buf: u64) -> (u64, u64) {
    let tv = |at: u64| env.u64_at(at) * 1_000_000_000 + env.u64_at(at + 8) * 1_000;
    (tv(buf), tv(buf + 16))
}

#[test]
fn getrusage_times_and_wait_report_cpu_time() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        env.tasks.cpu_clock_start(env.task);
        env.tasks
            .in_user_mode(env.task, || spin_for(Duration::from_millis(20)));
        spin_for(Duration::from_millis(10));

        let ru = env.alloc(144);
        env.ok("getrusage", &[RUSAGE_THREAD, ru]);
        let (user, sys) = rusage_nanos(&env, ru);
        assert!(
            user >= 20_000_000 && sys >= 10_000_000,
            "{arch:?}: {user} {sys}"
        );
        env.ok("getrusage", &[RUSAGE_SELF, ru]);
        assert!(rusage_nanos(&env, ru).0 >= 20_000_000);
        env.ok("getrusage", &[RUSAGE_CHILDREN, ru]);
        assert_eq!(rusage_nanos(&env, ru), (0, 0));

        // A child's time reaches the parent only once the child is reaped.
        let owner = env.owner.as_ref().unwrap();
        let child = env
            .tasks
            .fork_process(owner, ForkOptions::default(), &env.thread)
            .unwrap();
        env.tasks.cpu_clock_start(child.task);
        env.tasks
            .in_user_mode(child.task, || spin_for(Duration::from_millis(30)));
        env.tasks.exit_task(child.owner, 0, &env.thread);
        env.ok("getrusage", &[RUSAGE_CHILDREN, ru]);
        assert_eq!(rusage_nanos(&env, ru), (0, 0), "zombie not yet waited for");
        let res = env
            .tasks
            .wait_for_child(
                env.owner.as_ref().unwrap(),
                child.tgid as i32,
                0,
                &mut env.thread,
                &mut env.deferred,
            )
            .unwrap()
            .unwrap();
        assert!(
            res.cpu.user_ns >= 30_000_000,
            "{arch:?}: wait cpu {:?}",
            res.cpu
        );
        env.ok("getrusage", &[RUSAGE_CHILDREN, ru]);
        let (cu, _) = rusage_nanos(&env, ru);
        assert!(cu >= 30_000_000, "{arch:?}: children utime {cu}");

        let tms = env.alloc(32);
        env.ok("times", &[tms]);
        assert!(env.u64_at(tms) >= 2, "tms_utime in ticks");
        assert!(env.u64_at(tms + 16) >= 3, "tms_cutime in ticks");
        assert_eq!(env.err("getrusage", &[7, ru]), Errno::EINVAL);
    }
}

// ============================================================================
// /proc/<pid>/{statm,fdinfo,comm}
// ============================================================================

#[test]
fn proc_statm_reports_the_live_virtual_size() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let pages = |s: String| -> u64 { s.split(' ').next().unwrap().parse().unwrap() };
        let before = pages(env.contents("/proc/self/statm"));
        assert!(before >= SCRATCH_LEN / PAGE, "{arch:?}: {before}");
        let maps_before = env.contents("/proc/self/maps").lines().count();
        let len = 100 * PAGE;
        env.ok(
            "mmap",
            &[
                0,
                len,
                PROT_READ,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1i64 as u64,
                0,
            ],
        );
        let after = env.contents("/proc/self/statm");
        assert_eq!(pages(after.clone()), before + 100);
        assert_eq!(after.trim_end().split(' ').count(), 7);
        assert_eq!(
            env.status_field("VmSize").trim(),
            format!("{} kB", (before + 100) * 4)
        );
        assert_eq!(
            env.contents("/proc/self/maps").lines().count(),
            maps_before + 1
        );
    }
}

#[test]
fn proc_fdinfo_reports_pos_flags_and_mount() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let fd = env.open("/tmp/f", O_CREAT | O_RDWR | O_APPEND | O_CLOEXEC);
        env.write_fd(fd, b"hello");
        let info = env.contents(&format!("/proc/self/fdinfo/{fd}"));
        let largefile = match arch {
            ArchKind::Arm64 => 0o400000,
            ArchKind::X86_64 => 0o100000,
        };
        let flags = O_RDWR | O_APPEND | O_CLOEXEC | largefile;
        assert!(info.contains("pos:\t5\n"), "{arch:?}: {info}");
        assert!(
            info.contains(&format!("flags:\t0{flags:o}\n")),
            "{arch:?}: {info}"
        );
        assert!(info.contains("mnt_id:\t"), "{info}");

        let mode = env.lstat_mode(&format!("/proc/self/fdinfo/{fd}")).unwrap();
        assert_eq!(mode & S_IFMT, S_IFREG);
        assert_eq!(mode & 0o777, 0o444);
        assert_eq!(
            env.lstat_mode(&format!("/proc/self/fdinfo/0{fd}")),
            Err(Errno::ENOENT)
        );

        let fd2 = env.open("/tmp", O_RDONLY);
        assert_eq!(
            env.list_dir("/proc/self/fdinfo"),
            env.list_dir("/proc/self/fd")
        );
        assert!(env.list_dir("/proc/self/fdinfo").contains(&fd2.to_string()));
        env.ok("close", &[fd2]);
        assert_eq!(
            env.open_err(&format!("/proc/self/fdinfo/{fd2}"), O_RDONLY),
            Errno::ENOENT
        );
        env.ok("close", &[fd]);
    }
}

#[test]
fn proc_comm_follows_the_task_name() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let name = env.cstr("worker-thread-name-long");
        env.ok("prctl", &[15, name]);
        assert_eq!(
            env.contents("/proc/self/comm"),
            "worker-thread-n\n",
            "{arch:?}"
        );
        assert!(
            env.contents("/proc/self/stat")
                .contains("(worker-thread-n)")
        );
        assert_eq!(env.status_field("Name"), "worker-thread-n");

        let fd = env.open("/proc/self/comm", 1);
        env.write_fd(fd, b"renamed");
        env.ok("close", &[fd]);
        let out = env.alloc(16);
        env.ok("prctl", &[16, out]);
        assert_eq!(&env.read(out, 8), b"renamed\0");

        env.tasks
            .set_comm_from_exec_path(env.task, b"/usr/bin/true");
        assert_eq!(env.contents("/proc/self/comm"), "true\n");
    }
}

// ============================================================================
// getitimer / setitimer / alarm
// ============================================================================

const ITIMER_REAL: u64 = 0;
const ITIMER_VIRTUAL: u64 = 1;
const ITIMER_PROF: u64 = 2;

fn put_itimerval(env: &Env, interval_us: i64, value_us: i64) -> u64 {
    let mut b = Vec::new();
    for us in [interval_us, value_us] {
        b.extend_from_slice(&(us / 1_000_000).to_le_bytes());
        b.extend_from_slice(&(us % 1_000_000).to_le_bytes());
    }
    env.put(&b)
}

/// `(interval, value)` in microseconds.
fn itimerval_at(env: &Env, at: u64) -> (u64, u64) {
    let tv = |a: u64| env.u64_at(a) * 1_000_000 + env.u64_at(a + 8);
    (tv(at), tv(at + 16))
}

fn getitimer(env: &mut Env, which: u64) -> (u64, u64) {
    let cur = env.alloc(32);
    env.ok("getitimer", &[which, cur]);
    itimerval_at(env, cur)
}

#[test]
fn setitimer_reports_remaining_time_and_the_old_setting() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        assert_eq!(getitimer(&mut env, ITIMER_REAL), (0, 0));

        let new = put_itimerval(&env, 250_000, 2_500_000);
        let old = env.alloc(32);
        env.ok("setitimer", &[ITIMER_REAL, new, old]);
        assert_eq!(itimerval_at(&env, old), (0, 0));
        let (interval, left) = getitimer(&mut env, ITIMER_REAL);
        assert_eq!(interval, 250_000);
        assert!(left > 2_000_000 && left <= 2_500_000, "{arch:?}: {left}");

        // A null new value disarms and still reports the old one.
        env.ok("setitimer", &[ITIMER_REAL, 0, old]);
        let (interval, left) = itimerval_at(&env, old);
        assert_eq!(interval, 250_000);
        assert!(left > 2_000_000 && left <= 2_500_000);
        assert_eq!(getitimer(&mut env, ITIMER_REAL), (0, 0), "interval cleared");

        // A disarmed CPU timer keeps its interval, as on Linux.
        let only_interval = put_itimerval(&env, 40_000, 0);
        env.ok("setitimer", &[ITIMER_PROF, only_interval, 0]);
        assert_eq!(getitimer(&mut env, ITIMER_PROF), (40_000, 0));

        let bad_usec = put_itimerval(&env, 0, 0);
        env.write(bad_usec + 24, &1_000_000i64.to_le_bytes());
        assert_eq!(
            env.err("setitimer", &[ITIMER_REAL, bad_usec, 0]),
            Errno::EINVAL
        );
        let bad_sec = put_itimerval(&env, 0, 0);
        env.write(bad_sec, &(-1i64).to_le_bytes());
        assert_eq!(
            env.err("setitimer", &[ITIMER_REAL, bad_sec, 0]),
            Errno::EINVAL
        );
        assert_eq!(env.err("setitimer", &[3, new, 0]), Errno::EINVAL);
        assert_eq!(env.err("setitimer", &[ITIMER_REAL, 8, 0]), Errno::EFAULT);
        assert_eq!(env.err("setitimer", &[ITIMER_REAL, new, 8]), Errno::EFAULT);
        assert_eq!(env.err("getitimer", &[3, old]), Errno::EINVAL);
        assert_eq!(env.err("getitimer", &[ITIMER_REAL, 8]), Errno::EFAULT);
    }
}

#[test]
fn cpu_itimers_count_running_time_only() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        env.tasks.cpu_clock_start(env.task);
        // Wide margins: the host may be loaded.
        let new = put_itimerval(&env, 0, 300_000);
        env.ok("setitimer", &[ITIMER_VIRTUAL, new, 0]);
        env.ok("setitimer", &[ITIMER_PROF, new, 0]);
        // System time advances PROF but not VIRTUAL.
        spin_for(Duration::from_millis(10));
        let virt = getitimer(&mut env, ITIMER_VIRTUAL).1;
        let prof = getitimer(&mut env, ITIMER_PROF).1;
        assert!(virt > 290_000, "{arch:?}: virtual {virt}");
        assert!(prof <= 290_000, "{arch:?}: prof {prof}");

        env.tasks.cpu_clock_stop(env.task);
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            getitimer(&mut env, ITIMER_PROF).1 >= prof.saturating_sub(1_000),
            "blocked time not counted"
        );
        assert!(!env.tasks.fire_due_itimers(env.thread_group, &env.thread));

        env.tasks.cpu_clock_start(env.task);
        env.tasks
            .in_user_mode(env.task, || spin_for(Duration::from_millis(310)));
        assert!(env.tasks.fire_due_itimers(env.thread_group, &env.thread));
        assert_eq!(
            getitimer(&mut env, ITIMER_VIRTUAL),
            (0, 0),
            "one-shot disarmed"
        );
        assert_eq!(getitimer(&mut env, ITIMER_PROF), (0, 0));
        let pending = env
            .tasks
            .pending_signals(env.owner.as_ref().unwrap(), &env.thread);
        assert!(
            pending.contains(26) && pending.contains(27),
            "SIGVTALRM and SIGPROF"
        );
    }
}

#[test]
fn interval_itimer_reloads_and_fork_children_start_disarmed() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let new = put_itimerval(&env, 20_000, 5_000);
        env.ok("setitimer", &[ITIMER_REAL, new, 0]);
        std::thread::sleep(Duration::from_millis(10));
        assert!(env.tasks.fire_due_itimers(env.thread_group, &env.thread));
        let (interval, left) = getitimer(&mut env, ITIMER_REAL);
        assert_eq!(interval, 20_000);
        assert!(left > 0 && left <= 20_000, "{arch:?}: reloaded {left}");
        assert!(env.tasks.itimer_check_at(env.thread_group).is_some());

        let owner = env.owner.as_ref().unwrap();
        let child = env
            .tasks
            .fork_process(owner, ForkOptions::default(), &env.thread)
            .unwrap();
        let child_tg = env
            .tasks
            .task_meta(&env.thread, child.task)
            .unwrap()
            .thread_group;
        assert_eq!(
            env.tasks.itimer(child_tg, ITIMER_REAL as u32).unwrap(),
            ItimerValue::default()
        );
        assert_eq!(env.tasks.itimer_check_at(child_tg), None);
        env.tasks.exit_task(child.owner, 0, &env.thread);
    }
}

#[test]
fn alarm_returns_the_previous_seconds_rounded() {
    let mut env = Env::new(ArchKind::X86_64);
    assert_eq!(env.ok("alarm", &[10]), 0);
    // 9.9x s left rounds up to 10.
    assert_eq!(env.ok("alarm", &[3]), 10);
    let (interval, left) = getitimer(&mut env, ITIMER_REAL);
    assert_eq!(interval, 0);
    assert!(left > 2_900_000 && left <= 3_000_000);
    // Less than one second left still reports 1.
    let short = put_itimerval(&env, 0, 300_000);
    env.ok("setitimer", &[ITIMER_REAL, short, 0]);
    assert_eq!(env.ok("alarm", &[0]), 1);
    assert_eq!(getitimer(&mut env, ITIMER_REAL), (0, 0));
    assert_eq!(env.ok("alarm", &[0]), 0);
}

#[test]
fn every_added_syscall_is_registered_on_both_tables() {
    let alarm = sys::REGISTERED_SYSCALLS
        .iter()
        .find(|s| s.name == "alarm")
        .unwrap();
    assert_eq!((alarm.nr_arm64, alarm.nr_x86_64), (None, Some(37)));
    for (name, arm64, x86) in [
        ("capget", 90, 125),
        ("capset", 91, 126),
        ("getitimer", 102, 36),
        ("setitimer", 103, 38),
    ] {
        let spec = sys::REGISTERED_SYSCALLS
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name}"));
        assert_eq!(
            (spec.nr_arm64, spec.nr_x86_64),
            (Some(arm64), Some(x86)),
            "{name}"
        );
    }
    let _ = CLOCK_MONOTONIC;
}

// ============================================================================
// /proc/<pid>/fd magic links
// ============================================================================

#[test]
fn proc_fd_links_reopen_the_file_including_after_unlink() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let ro = env.open("/tmp/x", O_CREAT | O_RDONLY);
        assert_eq!(
            env.readlink(&format!("/proc/self/fd/{ro}")).unwrap(),
            "/tmp/x"
        );
        let p = env.cstr("/tmp/x");
        env.ok("unlinkat", &[AT_FDCWD, p, 0]);
        let fresh = env.open("/tmp/x", O_CREAT | O_RDWR);
        env.write_fd(fresh, b"bbb");
        env.ok("close", &[fresh]);

        // A new description on the same (deleted) inode, with its own access mode.
        let rw = env.open(&format!("/proc/self/fd/{ro}"), O_RDWR);
        assert_ne!(rw, ro);
        let buf = env.put(b"ccc");
        env.ok("pwrite64", &[rw, buf, 3, 0]);
        assert_eq!(env.read_fd(ro, 16), b"ccc", "{arch:?}");
        assert_eq!(env.contents("/tmp/x"), "bbb");
        assert_eq!(
            env.readlink(&format!("/proc/self/fd/{ro}")).unwrap(),
            "/tmp/x (deleted)"
        );

        // Offsets are per description.
        env.ok("lseek", &[rw, 1, 0]);
        assert_eq!(env.read_fd(rw, 16), b"cc");

        let nofollow = match arch {
            ArchKind::Arm64 => 0o100000,
            ArchKind::X86_64 => 0o400000,
        };
        assert_eq!(
            env.open_err(&format!("/proc/self/fd/{ro}"), O_RDONLY | nofollow),
            Errno::ELOOP
        );
        assert_eq!(
            env.open_err(&format!("/proc/self/fd/{ro}/y"), O_RDONLY),
            Errno::ENOTDIR
        );
        assert_eq!(
            env.lstat_mode(&format!("/proc/self/fd/{ro}")).unwrap() & S_IFMT,
            0o120000
        );
        env.ok("close", &[rw]);
        env.ok("close", &[ro]);
    }
}

#[test]
fn proc_fd_link_to_a_deleted_directory_can_be_entered() {
    let mut env = Env::new(ArchKind::X86_64);
    for d in ["/tmp/outer", "/tmp/outer/inner"] {
        let p = env.cstr(d);
        env.ok("mkdirat", &[AT_FDCWD, p, 0o755]);
    }
    let dir = env.open("/tmp/outer/inner", O_RDONLY | 0o200000);
    for d in ["/tmp/outer/inner", "/tmp/outer"] {
        let p = env.cstr(d);
        env.ok("unlinkat", &[AT_FDCWD, p, 0x200]);
    }
    let p = env.cstr(&format!("/proc/self/fd/{dir}"));
    env.ok("chdir", &[p]);
    let p = env.cstr("/tmp");
    env.ok("chdir", &[p]);
}

/// Stand-in for the warden console: a pathless custom kind that records writes.
struct Sink(std::sync::Mutex<Vec<(u64, Vec<u8>)>>);

impl FileOps for Sink {
    fn read(&self, _: &FileOpContext<'_>, _: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EBADF)
    }
    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        self.0.lock().unwrap().push((ctx.backend_id, data.to_vec()));
        Ok(data.len())
    }
}

/// `echo x > /dev/stdout` in bash: `/dev/stdout` is `/proc/self/fd/1`, a pathless console.
#[test]
fn proc_fd_link_reopens_a_custom_pathless_kind() {
    let mut env = Env::new(ArchKind::X86_64);
    let kind = FileKind(FileKind::CUSTOM_BASE + 7);
    let sink = Arc::new(Sink(std::sync::Mutex::new(Vec::new())));
    env.vfs
        .register_file_ops(kind, Arc::clone(&sink) as Arc<dyn FileOps>);
    let fd = env
        .vfs
        .create_anon_fd(&env.thread, &env.fds, kind, OpenFlags::WRONLY, 1, 0)
        .unwrap();
    let again = env.open(&format!("/proc/self/fd/{fd}"), O_WRONLY);
    assert_ne!(again, u64::from(fd));
    env.write_fd(again, b"x\n");
    assert_eq!(*sink.0.lock().unwrap(), vec![(1, b"x\n".to_vec())]);
    env.ok("close", &[again]);
}

#[test]
fn proc_fd_links_to_pathless_files() {
    let mut env = Env::new(ArchKind::X86_64);
    let fds = env.alloc(8);
    env.ok("pipe2", &[fds, 0]);
    let (r, w) = (u64::from(env.u32_at(fds)), u64::from(env.u32_at(fds + 4)));
    let target = env.readlink(&format!("/proc/self/fd/{r}")).unwrap();
    assert!(
        target.starts_with("pipe:[") && target.ends_with(']'),
        "{target}"
    );
    assert_eq!(env.readlink(&format!("/proc/self/fd/{w}")).unwrap(), target);
    assert_eq!(
        env.open_err(&format!("/proc/self/fd/{r}/x"), O_RDONLY),
        Errno::ENOTDIR
    );
    // lstat must not hold a reference: closing the writer still gives EOF.
    env.lstat_mode(&format!("/proc/self/fd/{w}")).unwrap();
    env.lstat_mode(&format!("/proc/self/fdinfo/{w}")).unwrap();
    // Reopening an end makes a new description of the same pipe.
    let w2 = env.open(&format!("/proc/self/fd/{w}"), O_WRONLY);
    let r2 = env.open(&format!("/proc/self/fd/{w}"), O_RDONLY);
    env.write_fd(w2, b"via");
    assert_eq!(env.read_fd(r2, 3), b"via");
    env.write_fd(w, b"old");
    assert_eq!(env.read_fd(r, 3), b"old");
    // EOF only once every writer, reopened or not, is closed.
    env.ok("close", &[w]);
    env.ok("close", &[w2]);
    assert_eq!(env.read_fd(r, 4), b"");
    env.ok("close", &[r]);
    env.ok("close", &[r2]);
}

#[test]
fn proc_maps_shows_write_only_and_mapping_is_readable() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let va = env.ok(
            "mmap",
            &[
                0,
                PAGE,
                PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1i64 as u64,
                0,
            ],
        );
        // Guest write + read through syscalls on a PROT_WRITE-only mapping must succeed.
        let fd = env.open("/tmp/wo_check", O_CREAT | O_RDWR);
        env.mm.copy_out(env.as_handle, va, b"writeonly!").unwrap();
        assert_eq!(env.ok("write", &[fd, va, 10]), 10);
        env.ok("close", &[fd]);
        assert_eq!(env.contents("/tmp/wo_check"), "writeonly!");

        // `/proc/self/maps` must still display `-w-p`, NOT `rw-p`.
        let maps = env.contents("/proc/self/maps");
        let prefix = format!("{va:x}-{:x} ", va + PAGE);
        let line = maps
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("{arch:?}: missing {prefix} in:\n{maps}"));
        let perms = line.split_whitespace().nth(1).unwrap();
        assert_eq!(perms, "-w-p", "{arch:?}: unexpected perms in line: {line}");
    }
}

#[test]
fn proc_maps_shows_file_names_splits_unlinks_and_fork() {
    const MAP_SHARED: u64 = 1;

    for arch in ARCHES {
        let mut env = Env::new(arch);
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
            .unwrap();
        let (devfs, _devpts) = env
            .vfs
            .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
            .unwrap();
        devfs
            .filesystem()
            .create_entry(
                &env.thread,
                devfs.filesystem().root_dentry(),
                b"shm",
                &CreateInodeSpec::directory(0o1777),
                false,
            )
            .unwrap();
        let _shm = env
            .vfs
            .mount_tmpfs(&env.thread, env.fs_ctx, b"/dev/shm", TmpFsConfig::default())
            .unwrap();

        // Create and populate a 4-page file in /tmp.
        let fd = env.open("/tmp/mapped.dat", O_CREAT | O_RDWR);
        let page_buf = vec![b'A'; (4 * PAGE) as usize];
        env.write_fd(fd, &page_buf);
        let file_st = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/tmp/mapped.dat")
            .unwrap();
        let expected_dev = format!("{:02x}:{:02x}", major(file_st.dev), minor(file_st.dev));
        let expected_ino = file_st.ino.to_string();

        // Map 3 pages starting at file offset PAGE.
        let va = env.ok("mmap", &[0, 3 * PAGE, PROT_READ, MAP_PRIVATE, fd, PAGE]);

        let find_line = |maps: &str, start: u64, end: u64| -> String {
            let prefix = format!("{start:08x}-{end:08x} ");
            maps.lines()
                .find(|l| l.starts_with(&prefix))
                .unwrap_or_else(|| panic!("{arch:?}: missing {prefix} in:\n{maps}"))
                .to_string()
        };
        let parse_line = |line: &str| -> (String, String, String, String, Option<String>) {
            let mut parts = line.split_whitespace();
            let _range = parts.next().unwrap();
            let perms = parts.next().unwrap().to_string();
            let off = parts.next().unwrap().to_string();
            let dev = parts.next().unwrap().to_string();
            let ino = parts.next().unwrap().to_string();
            let name = parts.next().map(|first| {
                let rest: Vec<&str> = std::iter::once(first).chain(parts).collect();
                rest.join(" ")
            });
            (perms, off, dev, ino, name)
        };

        // 1. Whole mapping reports path, offset, major:minor, inode matching stat.
        let maps = env.contents("/proc/self/maps");
        let (perms, off, dev, ino, name) = parse_line(&find_line(&maps, va, va + 3 * PAGE));
        assert_eq!(perms, "r--p", "{arch:?}");
        assert_eq!(off, format!("{PAGE:08x}"), "{arch:?}");
        assert_eq!(dev, expected_dev, "{arch:?}");
        assert_eq!(ino, expected_ino, "{arch:?}");
        assert_eq!(name.as_deref(), Some("/tmp/mapped.dat"), "{arch:?}");

        // 2. Split with mprotect on the middle page: all 3 pieces keep name & offsets.
        env.ok("mprotect", &[va + PAGE, PAGE, PROT_READ | PROT_WRITE]);
        let maps = env.contents("/proc/self/maps");
        for (i, want_perms) in ["r--p", "rw-p", "r--p"].iter().enumerate() {
            let s = va + (i as u64) * PAGE;
            let (p, o, d, n_ino, n_path) = parse_line(&find_line(&maps, s, s + PAGE));
            assert_eq!(p, *want_perms, "{arch:?} piece {i}");
            assert_eq!(
                o,
                format!("{:08x}", PAGE + (i as u64) * PAGE),
                "{arch:?} piece {i}"
            );
            assert_eq!(d, expected_dev, "{arch:?} piece {i}");
            assert_eq!(n_ino, expected_ino, "{arch:?} piece {i}");
            assert_eq!(
                n_path.as_deref(),
                Some("/tmp/mapped.dat"),
                "{arch:?} piece {i}"
            );
        }

        // 3. Partial munmap of the middle page: outer pieces keep name & offsets.
        env.ok("munmap", &[va + PAGE, PAGE]);
        let maps = env.contents("/proc/self/maps");
        assert_eq!(
            parse_line(&find_line(&maps, va, va + PAGE)).4.as_deref(),
            Some("/tmp/mapped.dat")
        );
        let (_, right_off, _, _, right_name) =
            parse_line(&find_line(&maps, va + 2 * PAGE, va + 3 * PAGE));
        assert_eq!(right_off, format!("{:08x}", 3 * PAGE));
        assert_eq!(right_name.as_deref(), Some("/tmp/mapped.dat"));

        // 4. Unlink file and close fd: live mappings now report " (deleted)".
        let p_ptr = env.cstr("/tmp/mapped.dat");
        env.ok("unlinkat", &[AT_FDCWD, p_ptr, 0]);
        env.ok("close", &[fd]);
        let maps = env.contents("/proc/self/maps");
        assert_eq!(
            parse_line(&find_line(&maps, va, va + PAGE)).4.as_deref(),
            Some("/tmp/mapped.dat (deleted)"),
            "{arch:?}:\n{maps}"
        );
        assert_eq!(
            parse_line(&find_line(&maps, va + 2 * PAGE, va + 3 * PAGE))
                .4
                .as_deref(),
            Some("/tmp/mapped.dat (deleted)"),
            "{arch:?}:\n{maps}"
        );

        // 5. /dev/zero (private & shared), /dev/shm, memfd, brk ([heap]), stack ([stack]), anon.
        let dz_fd = env.open("/dev/zero", O_RDWR);
        let dz_st = env.vfs.stat(&env.thread, env.fs_ctx, b"/dev/zero").unwrap();
        let dz_dev = format!("{:02x}:{:02x}", major(dz_st.dev), minor(dz_st.dev));
        let dz_priv = env.ok(
            "mmap",
            &[0, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, dz_fd, 0],
        );
        let dz_shared = env.ok(
            "mmap",
            &[0, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, dz_fd, 0],
        );
        env.ok("close", &[dz_fd]);

        let shm_fd = env.open("/dev/shm/ring", O_CREAT | O_RDWR);
        env.write_fd(shm_fd, &vec![0u8; PAGE as usize]);
        let shm_st = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/dev/shm/ring")
            .unwrap();
        let shm_va = env.ok(
            "mmap",
            &[0, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, shm_fd, 0],
        );
        env.ok("close", &[shm_fd]);

        let anon_va = env.ok(
            "mmap",
            &[
                0,
                PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1i64 as u64,
                0,
            ],
        );

        let layout = env.mm.layout();
        let brk_base = layout.default_pie_base + 0x0100_0000;
        env.mm.init_brk(env.as_handle, brk_base).unwrap();
        let new_brk = env.ok("brk", &[brk_base + 2 * PAGE]);
        assert_eq!(new_brk, brk_base + 2 * PAGE);

        let stack_range = env
            .mm
            .map_stack(
                &env.thread,
                env.as_handle,
                layout.default_stack_top,
                2 * PAGE,
            )
            .unwrap();

        let maps = env.contents("/proc/self/maps");
        let (_, _, d, i, n) = parse_line(&find_line(&maps, dz_priv, dz_priv + PAGE));
        assert_eq!(
            (d.as_str(), i.as_str(), n.as_deref()),
            (
                dz_dev.as_str(),
                dz_st.ino.to_string().as_str(),
                Some("/dev/zero")
            )
        );
        let (_, _, _, _, n) = parse_line(&find_line(&maps, dz_shared, dz_shared + PAGE));
        assert_eq!(n.as_deref(), Some("/dev/zero (deleted)"));
        let (_, _, d, i, n) = parse_line(&find_line(&maps, shm_va, shm_va + PAGE));
        assert_eq!(
            (d.as_str(), i.as_str(), n.as_deref()),
            (
                format!("{:02x}:{:02x}", major(shm_st.dev), minor(shm_st.dev)).as_str(),
                shm_st.ino.to_string().as_str(),
                Some("/dev/shm/ring"),
            )
        );
        let (_, _, d, i, n) = parse_line(&find_line(&maps, anon_va, anon_va + PAGE));
        assert_eq!((d.as_str(), i.as_str(), n), ("00:00", "0", None));
        let (_, _, d, i, n) = parse_line(&find_line(&maps, brk_base, brk_base + 2 * PAGE));
        assert_eq!(
            (d.as_str(), i.as_str(), n.as_deref()),
            ("00:00", "0", Some("[heap]"))
        );
        let stack_end = stack_range.end().unwrap();
        let (_, _, d, i, n) = parse_line(&find_line(&maps, stack_range.start, stack_end));
        assert_eq!(
            (d.as_str(), i.as_str(), n.as_deref()),
            ("00:00", "0", Some("[stack]"))
        );

        // 6. Fork and verify the child's /proc/<child>/maps carries every name.
        let child_as = env.mm.fork_cow(&env.thread, env.as_handle).unwrap();
        let child = env
            .tasks
            .fork_process(
                env.owner.as_ref().unwrap(),
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: child_as,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        let child_maps = env.contents(&format!("/proc/{}/maps", child.tgid));
        assert_eq!(
            parse_line(&find_line(&child_maps, va, va + PAGE))
                .4
                .as_deref(),
            Some("/tmp/mapped.dat (deleted)"),
            "{arch:?} child:\n{child_maps}"
        );
        assert_eq!(
            parse_line(&find_line(&child_maps, dz_priv, dz_priv + PAGE))
                .4
                .as_deref(),
            Some("/dev/zero")
        );
        assert_eq!(
            parse_line(&find_line(&child_maps, shm_va, shm_va + PAGE))
                .4
                .as_deref(),
            Some("/dev/shm/ring")
        );
        assert_eq!(
            parse_line(&find_line(&child_maps, brk_base, brk_base + 2 * PAGE))
                .4
                .as_deref(),
            Some("[heap]")
        );
        assert_eq!(
            parse_line(&find_line(&child_maps, stack_range.start, stack_end))
                .4
                .as_deref(),
            Some("[stack]")
        );
        assert_eq!(
            parse_line(&find_line(&child_maps, anon_va, anon_va + PAGE)).4,
            None
        );

        env.tasks.exit_task(child.owner, 0, &env.thread);
        let _ = env.mm.put_address_space(&env.thread, child_as);
    }
}

#[test]
fn proc_maps_device_mapping_path_offset_splits_and_not_inherited_by_fork() {
    use rvisor_kernel_core::CacheMode;
    use rvisor_kernel_fs::{DeviceMapping, MmapRequest};

    const MAP_SHARED: u64 = 1;
    const CUSTOM_GPU_KIND: FileKind = FileKind::from_raw(FileKind::CUSTOM_BASE);

    struct CustomGpuOps;
    impl FileOps for CustomGpuOps {
        fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }

        fn write(&self, _ctx: &FileOpContext<'_>, _buf: &[u8]) -> Result<usize, Errno> {
            Err(Errno::EINVAL)
        }

        fn mmap(
            &self,
            _ctx: &FileOpContext<'_>,
            req: &MmapRequest,
        ) -> Result<DeviceMapping, Errno> {
            Ok(DeviceMapping {
                device_id: 7,
                offset: req.offset,
                cache_mode: CacheMode::WriteBack,
                path: Some(Arc::from("/dev/nvidia-uvm")),
                io: None,
                hold: Arc::new(()),
            })
        }
    }

    for arch in ARCHES {
        let mut env = Env::new(arch);
        env.vfs
            .register_file_ops(CUSTOM_GPU_KIND, Arc::new(CustomGpuOps));
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/dev", 0o755)
            .unwrap();
        let (devfs, _devpts) = env
            .vfs
            .mount_devfs(&env.thread, env.fs_ctx, b"/dev")
            .unwrap();
        let spec =
            CreateInodeSpec::char_dev(0o666, rvisor_kernel_fs::makedev(235, 0), CUSTOM_GPU_KIND, 0);
        devfs
            .filesystem()
            .create_entry(
                &env.thread,
                devfs.filesystem().root_dentry(),
                b"custom-gpu",
                &spec,
                false,
            )
            .unwrap();

        let dev_st = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/dev/custom-gpu")
            .unwrap();
        let expected_dev = format!("{:02x}:{:02x}", major(dev_st.dev), minor(dev_st.dev));
        let expected_ino = dev_st.ino.to_string();

        let fd = env.open("/dev/custom-gpu", O_RDWR);
        let va = env.ok(
            "mmap",
            &[
                0,
                3 * PAGE,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                2 * PAGE,
            ],
        );

        let find_line = |maps: &str, start: u64, end: u64| -> String {
            let prefix = format!("{start:08x}-{end:08x} ");
            maps.lines()
                .find(|l| l.starts_with(&prefix))
                .unwrap_or_else(|| panic!("{arch:?}: missing {prefix} in:\n{maps}"))
                .to_string()
        };
        let parse_line = |line: &str| -> (String, String, String, String, Option<String>) {
            let mut parts = line.split_whitespace();
            let _range = parts.next().unwrap();
            let perms = parts.next().unwrap().to_string();
            let off = parts.next().unwrap().to_string();
            let dev = parts.next().unwrap().to_string();
            let ino = parts.next().unwrap().to_string();
            let name = parts.next().map(|first| {
                let rest: Vec<&str> = std::iter::once(first).chain(parts).collect();
                rest.join(" ")
            });
            (perms, off, dev, ino, name)
        };

        // 1. Initial mapping reports DeviceMapping::path, non-zero offset, perms, and dev major:minor.
        let maps = env.contents("/proc/self/maps");
        let (perms, off, dev, ino, name) = parse_line(&find_line(&maps, va, va + 3 * PAGE));
        assert_eq!(perms, "rw-s", "{arch:?}");
        assert_eq!(off, format!("{:08x}", 2 * PAGE), "{arch:?}");
        assert_eq!(dev, expected_dev, "{arch:?}");
        assert_eq!(ino, expected_ino, "{arch:?}");
        assert_eq!(name.as_deref(), Some("/dev/nvidia-uvm"), "{arch:?}");

        // 2. Split via mprotect on middle page: offsets advance, path & dev stay intact.
        env.ok("mprotect", &[va + PAGE, PAGE, PROT_READ]);
        let maps = env.contents("/proc/self/maps");
        for (i, want_perms) in ["rw-s", "r--s", "rw-s"].iter().enumerate() {
            let s = va + (i as u64) * PAGE;
            let (p, o, d, n_ino, n_path) = parse_line(&find_line(&maps, s, s + PAGE));
            assert_eq!(p, *want_perms, "{arch:?} piece {i}");
            assert_eq!(
                o,
                format!("{:08x}", (2 + i as u64) * PAGE),
                "{arch:?} piece {i}"
            );
            assert_eq!(d, expected_dev, "{arch:?} piece {i}");
            assert_eq!(n_ino, expected_ino, "{arch:?} piece {i}");
            assert_eq!(
                n_path.as_deref(),
                Some("/dev/nvidia-uvm"),
                "{arch:?} piece {i}"
            );
        }

        // 3. Split via munmap of middle page: outer pieces keep path & offsets.
        env.ok("munmap", &[va + PAGE, PAGE]);
        let maps = env.contents("/proc/self/maps");
        let (_, left_off, _, _, left_name) = parse_line(&find_line(&maps, va, va + PAGE));
        assert_eq!(left_off, format!("{:08x}", 2 * PAGE), "{arch:?}");
        assert_eq!(left_name.as_deref(), Some("/dev/nvidia-uvm"), "{arch:?}");
        let (_, right_off, _, _, right_name) =
            parse_line(&find_line(&maps, va + 2 * PAGE, va + 3 * PAGE));
        assert_eq!(right_off, format!("{:08x}", 4 * PAGE), "{arch:?}");
        assert_eq!(right_name.as_deref(), Some("/dev/nvidia-uvm"), "{arch:?}");

        // 4. Device mappings are NOT inherited across fork.
        let child_as = env.mm.fork_cow(&env.thread, env.as_handle).unwrap();
        let child = env
            .tasks
            .fork_process(
                env.owner.as_ref().unwrap(),
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: child_as,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        let child_maps = env.contents(&format!("/proc/{}/maps", child.tgid));
        assert!(
            !child_maps.contains("/dev/nvidia-uvm"),
            "{arch:?}: device mapping must not be inherited by fork:\n{child_maps}"
        );

        env.ok("close", &[fd]);
        env.tasks.exit_task(child.owner, 0, &env.thread);
        let _ = env.mm.put_address_space(&env.thread, child_as);
    }
}

#[test]
fn proc_maps_fixed_trims_brk_shrink_open_unlink_thread_stack_and_rename() {
    const MAP_FIXED: u64 = 0x10;
    const MAP_STACK: u64 = 0x20000;

    for arch in ARCHES {
        let mut env = Env::new(arch);

        let find_line = |maps: &str, start: u64, end: u64| -> String {
            let prefix = format!("{start:08x}-{end:08x} ");
            maps.lines()
                .find(|l| l.starts_with(&prefix))
                .unwrap_or_else(|| panic!("{arch:?}: missing {prefix} in:\n{maps}"))
                .to_string()
        };
        let parse_line = |line: &str| -> (String, String, String, String, Option<String>) {
            let mut parts = line.split_whitespace();
            let _range = parts.next().unwrap();
            let perms = parts.next().unwrap().to_string();
            let off = parts.next().unwrap().to_string();
            let dev = parts.next().unwrap().to_string();
            let ino = parts.next().unwrap().to_string();
            let name = parts.next().map(|first| {
                let rest: Vec<&str> = std::iter::once(first).chain(parts).collect();
                rest.join(" ")
            });
            (perms, off, dev, ino, name)
        };

        // 1. MAP_FIXED over part of a named mapping + left/right munmap trims.
        let fd = env.open("/tmp/trims.dat", O_CREAT | O_RDWR);
        env.write_fd(fd, &vec![b'T'; (6 * PAGE) as usize]);
        let va = env.ok("mmap", &[0, 5 * PAGE, PROT_READ, MAP_PRIVATE, fd, PAGE]);

        // Overwrite page 2 (middle) with an anonymous MAP_FIXED mapping.
        env.ok(
            "mmap",
            &[
                va + 2 * PAGE,
                PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                -1i64 as u64,
                0,
            ],
        );
        let maps = env.contents("/proc/self/maps");
        let (_, off_l, _, _, name_l) = parse_line(&find_line(&maps, va, va + 2 * PAGE));
        assert_eq!(off_l, format!("{PAGE:08x}"), "{arch:?}");
        assert_eq!(name_l.as_deref(), Some("/tmp/trims.dat"), "{arch:?}");
        let (_, _, _, _, name_mid) = parse_line(&find_line(&maps, va + 2 * PAGE, va + 3 * PAGE));
        assert_eq!(name_mid, None, "{arch:?}: MAP_FIXED anon must be unnamed");
        let (_, off_r, _, _, name_r) = parse_line(&find_line(&maps, va + 3 * PAGE, va + 5 * PAGE));
        assert_eq!(off_r, format!("{:08x}", 4 * PAGE), "{arch:?}");
        assert_eq!(name_r.as_deref(), Some("/tmp/trims.dat"), "{arch:?}");

        // Left trim: munmap first page of left piece -> remaining [va+PAGE, va+2*PAGE) advances offset.
        env.ok("munmap", &[va, PAGE]);
        // Right trim: munmap last page of right piece -> remaining [va+3*PAGE, va+4*PAGE) keeps offset.
        env.ok("munmap", &[va + 4 * PAGE, PAGE]);
        let maps = env.contents("/proc/self/maps");
        let (_, off_l2, _, _, name_l2) = parse_line(&find_line(&maps, va + PAGE, va + 2 * PAGE));
        assert_eq!(off_l2, format!("{:08x}", 2 * PAGE), "{arch:?}");
        assert_eq!(name_l2.as_deref(), Some("/tmp/trims.dat"), "{arch:?}");
        let (_, off_r2, _, _, name_r2) =
            parse_line(&find_line(&maps, va + 3 * PAGE, va + 4 * PAGE));
        assert_eq!(off_r2, format!("{:08x}", 4 * PAGE), "{arch:?}");
        assert_eq!(name_r2.as_deref(), Some("/tmp/trims.dat"), "{arch:?}");

        // 2. Rename live path (Item 8): rename /tmp/trims.dat -> /tmp/renamed.dat while mapped.
        let old_p = env.cstr("/tmp/trims.dat");
        let new_p = env.cstr("/tmp/renamed.dat");
        env.ok("renameat2", &[AT_FDCWD, old_p, AT_FDCWD, new_p, 0]);
        let maps = env.contents("/proc/self/maps");
        assert_eq!(
            parse_line(&find_line(&maps, va + PAGE, va + 2 * PAGE))
                .4
                .as_deref(),
            Some("/tmp/renamed.dat"),
            "{arch:?}:\n{maps}"
        );

        // 3. Unlink while FD is STILL OPEN: immediately reports " (deleted)" with renamed path.
        let unl_p = env.cstr("/tmp/renamed.dat");
        env.ok("unlinkat", &[AT_FDCWD, unl_p, 0]);
        let maps = env.contents("/proc/self/maps");
        assert_eq!(
            parse_line(&find_line(&maps, va + PAGE, va + 2 * PAGE))
                .4
                .as_deref(),
            Some("/tmp/renamed.dat (deleted)"),
            "{arch:?}:\n{maps}"
        );
        env.ok("close", &[fd]);

        // 4. brk grow then shrink (partial shrink keeps [heap]; full shrink removes [heap]).
        let layout = env.mm.layout();
        let brk_base = layout.default_pie_base + 0x0100_0000;
        env.mm.init_brk(env.as_handle, brk_base).unwrap();
        assert_eq!(env.ok("brk", &[brk_base + 3 * PAGE]), brk_base + 3 * PAGE);
        assert_eq!(env.ok("brk", &[brk_base + PAGE]), brk_base + PAGE);
        let maps = env.contents("/proc/self/maps");
        assert_eq!(
            parse_line(&find_line(&maps, brk_base, brk_base + PAGE))
                .4
                .as_deref(),
            Some("[heap]"),
            "{arch:?}"
        );
        assert_eq!(env.ok("brk", &[brk_base]), brk_base);
        let maps = env.contents("/proc/self/maps");
        assert!(
            !maps.contains("[heap]"),
            "{arch:?}: full brk shrink must remove [heap]:\n{maps}"
        );

        // 5. Thread stacks allocated via mmap(MAP_STACK) stay unnamed (only main stack is [stack]).
        let tstack = env.ok(
            "mmap",
            &[
                0,
                2 * PAGE,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK,
                -1i64 as u64,
                0,
            ],
        );
        let maps = env.contents("/proc/self/maps");
        assert_eq!(
            parse_line(&find_line(&maps, tstack, tstack + 2 * PAGE)).4,
            None,
            "{arch:?}: thread stack must stay unnamed"
        );
    }
}

#[test]
fn proc_maps_dynamic_executable_names_exe_and_interp() {
    const DYN_VADDR: u64 = 0x0000_0000_0040_0000;

    fn make_et_dyn_interp(arch: ArchKind) -> Vec<u8> {
        let mut img = vec![0u8; PAGE as usize];
        let put = |img: &mut Vec<u8>, at: usize, v: &[u8]| img[at..at + v.len()].copy_from_slice(v);
        let machine: u16 = if arch == ArchKind::Arm64 { 183 } else { 62 };
        put(&mut img, 0, b"\x7fELF\x02\x01\x01");
        put(&mut img, 16, &3u16.to_le_bytes()); // ET_DYN
        put(&mut img, 18, &machine.to_le_bytes());
        put(&mut img, 20, &1u32.to_le_bytes());
        put(&mut img, 24, &0x200u64.to_le_bytes());
        put(&mut img, 32, &64u64.to_le_bytes());
        for (at, v) in [(52, 64u16), (54, 56), (56, 1)] {
            put(&mut img, at, &v.to_le_bytes());
        }
        let ph = 64;
        put(&mut img, ph, &1u32.to_le_bytes()); // PT_LOAD
        put(&mut img, ph + 4, &5u32.to_le_bytes()); // PF_R | PF_X
        for (at, v) in [
            (8, 0u64),
            (16, 0),
            (24, 0),
            (32, PAGE),
            (40, PAGE),
            (48, PAGE),
        ] {
            put(&mut img, ph + at, &v.to_le_bytes());
        }
        img
    }

    fn make_dynamic_exe(arch: ArchKind, interp: &[u8]) -> Vec<u8> {
        let mut img = vec![0u8; PAGE as usize];
        let put = |img: &mut Vec<u8>, at: usize, v: &[u8]| img[at..at + v.len()].copy_from_slice(v);
        let machine: u16 = if arch == ArchKind::Arm64 { 183 } else { 62 };
        put(&mut img, 0, b"\x7fELF\x02\x01\x01");
        put(&mut img, 16, &2u16.to_le_bytes()); // ET_EXEC
        put(&mut img, 18, &machine.to_le_bytes());
        put(&mut img, 20, &1u32.to_le_bytes());
        put(&mut img, 24, &(DYN_VADDR + 0x200).to_le_bytes());
        put(&mut img, 32, &64u64.to_le_bytes());
        for (at, v) in [(52, 64u16), (54, 56), (56, 2)] {
            put(&mut img, at, &v.to_le_bytes());
        }
        let interp_len = interp.len() as u64 + 1;
        for (i, (p_type, flags, off, size, align)) in [
            (3u32, 4u32, 0x100u64, interp_len, 1u64),
            (1, 5, 0, PAGE, PAGE),
        ]
        .into_iter()
        .enumerate()
        {
            let ph = 64 + 56 * i;
            put(&mut img, ph, &p_type.to_le_bytes());
            put(&mut img, ph + 4, &flags.to_le_bytes());
            for (at, v) in [(8, off), (16, DYN_VADDR + off), (24, DYN_VADDR + off)] {
                put(&mut img, ph + at, &v.to_le_bytes());
            }
            for (at, v) in [(32, size), (40, size), (48, align)] {
                put(&mut img, ph + at, &v.to_le_bytes());
            }
        }
        put(&mut img, 0x100, interp);
        img
    }

    for arch in ARCHES {
        let mut env = Env::new(arch);
        env.vfs
            .mkdir(&env.thread, env.fs_ctx, b"/lib", 0o755)
            .unwrap();
        let ld_fd = env
            .vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/lib/ld-test.so",
                OpenFlags::CREAT | OpenFlags::WRONLY | OpenFlags::TRUNC,
                0o755,
            )
            .unwrap();
        env.vfs
            .write(&env.thread, &env.fds, ld_fd, &make_et_dyn_interp(arch))
            .unwrap();
        env.vfs.close(&env.thread, &env.fds, ld_fd).unwrap();

        let exe_fd = env
            .vfs
            .open(
                &env.thread,
                env.fs_ctx,
                &env.fds,
                b"/tmp/dyn-app",
                OpenFlags::CREAT | OpenFlags::WRONLY | OpenFlags::TRUNC,
                0o755,
            )
            .unwrap();
        env.vfs
            .write(
                &env.thread,
                &env.fds,
                exe_fd,
                &make_dynamic_exe(arch, b"/lib/ld-test.so"),
            )
            .unwrap();
        env.vfs.close(&env.thread, &env.fds, exe_fd).unwrap();

        let new_as = env.mm.create_address_space(&env.thread).unwrap();
        let mut argv = vec![b"/tmp/dyn-app".to_vec()];
        let exe = rvisor_kernel_sys::Executable::open(
            &env.vfs,
            &env.thread,
            env.fs_ctx,
            b"/tmp/dyn-app",
            &mut argv,
        )
        .unwrap();
        let argv_slices: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        let spec = rvisor_kernel_sys::ElfLoadSpec {
            argv: &argv_slices,
            envp: &[],
            execfn: Some(b"/tmp/dyn-app"),
            ..rvisor_kernel_sys::ElfLoadSpec::default()
        };
        exe.load(env.mm.as_ref(), new_as, &spec).unwrap();

        let child = env
            .tasks
            .fork_process(
                env.owner.as_ref().unwrap(),
                ForkOptions {
                    handles: TaskHandleSet {
                        address_space: new_as,
                        ..TaskHandleSet::default()
                    },
                    ..ForkOptions::default()
                },
                &env.thread,
            )
            .unwrap();
        let maps = env.contents(&format!("/proc/{}/maps", child.tgid));
        assert!(
            maps.lines().any(|l| l.ends_with(" /tmp/dyn-app")),
            "{arch:?}: dynamic exe missing from /proc/<pid>/maps:\n{maps}"
        );
        assert!(
            maps.lines().any(|l| l.ends_with(" /lib/ld-test.so")),
            "{arch:?}: dynamic interpreter missing from /proc/<pid>/maps:\n{maps}"
        );
        assert!(
            maps.lines().any(|l| l.ends_with(" [stack]")),
            "{arch:?}: [stack] missing after dynamic load:\n{maps}"
        );
        env.tasks.exit_task(child.owner, 0, &env.thread);
        let _ = env.mm.put_address_space(&env.thread, new_as);
    }
}

#[test]
fn proc_status_credentials_groups_and_created_file_ownership() {
    for arch in ARCHES {
        let mut env = Env::new(arch);
        let grp_buf = env.alloc(16);
        env.write(
            grp_buf,
            &[
                10u32.to_le_bytes(),
                42u32.to_le_bytes(),
                100u32.to_le_bytes(),
            ]
            .concat(),
        );
        env.ok("setgroups", &[3, grp_buf]);
        env.ok("setresgid", &[2000, 2001, 2002]);
        env.ok("setresuid", &[1000, 1001, 1002]);

        assert_eq!(env.status_field("Uid"), "1000\t1001\t1002\t1001");
        assert_eq!(env.status_field("Gid"), "2000\t2001\t2002\t2001");
        assert_eq!(env.status_field("Groups"), "10 42 100");

        // Created regular file, directory, symlink, and fifo inherit (fsuid, fsgid) = (1001, 2001).
        let file_path = env.cstr("/tmp/owned-file");
        let fd = env.ok("openat", &[AT_FDCWD, file_path, O_CREAT | O_RDWR, 0o644]);
        env.ok("close", &[fd]);
        let st_file = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/tmp/owned-file")
            .unwrap();
        assert_eq!((st_file.uid, st_file.gid), (1001, 2001));

        let dir_path = env.cstr("/tmp/owned-dir");
        env.ok("mkdirat", &[AT_FDCWD, dir_path, 0o755]);
        let st_dir = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/tmp/owned-dir")
            .unwrap();
        assert_eq!((st_dir.uid, st_dir.gid), (1001, 2001));

        let target = env.cstr("/tmp/owned-file");
        let link = env.cstr("/tmp/owned-link");
        env.ok("symlinkat", &[target, AT_FDCWD, link]);
        let st_link = env
            .vfs
            .lstat(&env.thread, env.fs_ctx, b"/tmp/owned-link")
            .unwrap();
        assert_eq!((st_link.uid, st_link.gid), (1001, 2001));

        let fifo = env.cstr("/tmp/owned-fifo");
        env.ok("mknodat", &[AT_FDCWD, fifo, 0o010000 | 0o644, 0]);
        let st_fifo = env
            .vfs
            .stat(&env.thread, env.fs_ctx, b"/tmp/owned-fifo")
            .unwrap();
        assert_eq!((st_fifo.uid, st_fifo.gid), (1001, 2001));
    }
}
