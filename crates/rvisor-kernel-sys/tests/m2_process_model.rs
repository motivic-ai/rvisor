#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! M2 process model: `clone`, `clone3`, `fork`, `vfork`, `wait4`, `waitid`,
//! `execve`, thread exit, and multi-task execution.
//!
//! - Platform-free tests drive syscalls directly against a guest-less
//!   [`NullPlatform`] for both `arm64` and `x86_64` guests.
//! - Live tests run the musl-static `proc-model` fixture (`fixtures/proc_model.rs`)
//!   on every native platform of the host, one host thread and vCPU per guest task.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SIG_DFL, SIG_IGN, SIGCHLD, SIGKILL, SIGUSR1, SIGUSR2,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64, syscall as a64};
use rvisor_kernel_arch::x86_64::{FXSAVE_FP_LAYOUT, X86_64_LAYOUT, syscall as x64};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::kind::{AddressSpace, Task};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId, init_host,
};
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, OpenFlags, ProcProcessProvider, Vfs};
use rvisor_kernel_mm::{MmConfig, MmManager, VdsoConfig};
use rvisor_kernel_platform::vdso::{vdso_page_for_layout, vvar_page_for_layout};
use rvisor_kernel_platform::{BackingRegistry, ConsoleSink, LinuxHost};
use rvisor_kernel_sys::process::{
    CLONE_CHILD_CLEARTID, CLONE_CHILD_SETTID, CLONE_FILES, CLONE_FS, CLONE_NEWNS,
    CLONE_PARENT_SETTID, CLONE_SETTLS, CLONE_SIGHAND, CLONE_THREAD, CLONE_VM,
};
use rvisor_kernel_sys::{
    GuestMm, Kernel, KernelConfig, NewTask, SyscallArgs, SyscallCtx, SyscallOutcome, TaskExit,
    TaskSpawner, dispatch_syscall_arm64, dispatch_syscall_x86_64, run_guest_task,
};
use rvisor_kernel_table::{DeferredList, Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{
    FutexKey, SpawnedTask, StopTheWorldCoordinator, TaskHandleSet, TaskTables, WNOHANG,
    group_exit_signaled,
};

const ARCHES: [ArchKind; 2] = [ArchKind::Arm64, ArchKind::X86_64];
const PAGE: u64 = 4096;

// ============================================================================
// Host + console capture
// ============================================================================

struct HostState {
    host: &'static LinuxHost,
    registry: Arc<BackingRegistry>,
}

fn host_state() -> &'static HostState {
    static STATE: OnceLock<HostState> = OnceLock::new();
    STATE.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost =
            Box::leak(Box::new(LinuxHost::with_registry(Arc::clone(&registry))));
        init_host(host).expect("m2_process_model owns the process-wide Host");
        HostState { host, registry }
    })
}

/// Serializes console capture across tests and restores the sink on drop.
struct Console {
    buf: Arc<Mutex<Vec<u8>>>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Console {
    fn capture() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink_buf = Arc::clone(&buf);
        let sink: ConsoleSink =
            Arc::new(move |b: &[u8]| sink_buf.lock().unwrap().extend_from_slice(b));
        host_state().host.set_console_sink(Some(sink));
        Self { buf, _lock: lock }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        host_state().host.set_console_sink(None);
    }
}

// ============================================================================
// Fixture
// ============================================================================

fn musl_target(arch: ArchKind) -> (&'static str, &'static str) {
    match arch {
        ArchKind::Arm64 => ("aarch64-unknown-linux-musl", "aarch64-linux-musl"),
        ArchKind::X86_64 => ("x86_64-unknown-linux-musl", "x86_64-linux-musl"),
    }
}

fn proc_model_fixture(arch: ArchKind) -> Arc<Vec<u8>> {
    fixture(arch, "proc-model")
}

/// Fixture `name` (`fixtures/<name with _>.rs`) for `arch`: prebuilt by `cargo xtask
/// fixtures`, or compiled on demand with `rustc` into a fresh temporary file.
fn fixture(arch: ArchKind, name: &'static str) -> Arc<Vec<u8>> {
    type Cache = Vec<(ArchKind, &'static str, Arc<Vec<u8>>)>;
    static CACHE: Mutex<Cache> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, b)) = cache.iter().find(|(a, n, _)| *a == arch && *n == name) {
        return Arc::clone(b);
    }
    let (target, subdir) = musl_target(arch);
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let prebuilt = root.join("target/fixtures").join(subdir).join(name);
    let src = root.join(format!("fixtures/{}.rs", name.replace('-', "_")));
    let fresh = |p: &PathBuf| {
        let (Ok(b), Ok(s)) = (std::fs::metadata(p), std::fs::metadata(&src)) else {
            return false;
        };
        b.modified().ok() >= s.modified().ok()
    };
    let bytes = if fresh(&prebuilt) {
        std::fs::read(&prebuilt).expect("read proc-model fixture")
    } else {
        struct BuildDir(PathBuf);
        impl Drop for BuildDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let build_dir = BuildDir(std::env::temp_dir().join(format!(
            "rvisor-{name}-{subdir}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        std::fs::create_dir_all(&build_dir.0).expect("create fixture build dir");
        let out = build_dir.0.join(name);
        let output = std::process::Command::new("rustc")
            .current_dir(&root)
            .args([
                "--edition=2024",
                "--target",
                target,
                "-C",
                "linker=rust-lld",
            ])
            .args([
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-O",
                "-o",
            ])
            .arg(&out)
            .arg(&src)
            .output()
            .expect("invoke rustc for the fixture (or run `cargo xtask fixtures`)");
        assert!(
            output.status.success(),
            "building {name} for {target} failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::read(&out).expect("read compiled fixture")
    };
    let bytes = Arc::new(bytes);
    cache.push((arch, name, Arc::clone(&bytes)));
    bytes
}

// ============================================================================
// Guest-less platform for dispatch-level tests
// ============================================================================

struct NullPlatform {
    arch: ArchKind,
    next_space: AtomicU64,
}

impl NullPlatform {
    fn new(arch: ArchKind) -> Arc<Self> {
        Arc::new(Self {
            arch,
            next_space: AtomicU64::new(1),
        })
    }
}

impl Platform for NullPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: self.arch,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: match self.arch {
                ArchKind::Arm64 => Arm64::DEFAULT_FP_LAYOUT,
                ArchKind::X86_64 => FXSAVE_FP_LAYOUT,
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
    fn destroy_address_space(&self, _: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }
    fn destroy_vcpu(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn map(&self, _: SpaceId, _: GuestRange, _: MapSource, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }
    fn protect(&self, _: SpaceId, _: GuestRange, _: Prot) -> Result<(), PlatformError> {
        Ok(())
    }
    fn unmap(&self, _: SpaceId, _: GuestRange) -> Result<(), PlatformError> {
        Ok(())
    }
    fn run(&self, _: VcpuId, _: SpaceId, _: &mut Regs) -> Result<Exit, PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn get_fp_state(&self, _: VcpuId, _: &mut [u8]) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_fp_state(&self, _: VcpuId, _: &[u8]) -> Result<(), PlatformError> {
        Ok(())
    }
    fn kick(&self, _: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_dirty_tracking(&self, _: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

/// Records spawned tasks instead of running them.
#[derive(Default)]
struct CaptureSpawner {
    refuse: AtomicBool,
    spawned: Mutex<Vec<NewTask>>,
}

impl TaskSpawner for CaptureSpawner {
    fn spawn(&self, kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
        if self.refuse.swap(false, Ordering::Relaxed) {
            assert!(Arc::ptr_eq(
                &kernel.task_fd_table(task.owner.handle()).unwrap(),
                task.files.as_ref().unwrap()
            ));
            return Err(task);
        }
        self.spawned.lock().unwrap().push(task);
        Ok(())
    }
}

struct Env {
    arch: ArchKind,
    pool: Arc<ExtentPool>,
    tasks: Arc<TaskTables>,
    mm: Arc<MmManager<NullPlatform>>,
    vfs: Arc<Vfs>,
    _root: MemFs,
    kernel: Option<Arc<Kernel>>,
    spawner: Arc<CaptureSpawner>,
    thread: RegisteredThread,
    deferred: DeferredList,
    _quiescence: Arc<QuiescenceDomain>,
}

impl Env {
    fn new(arch: ArchKind) -> (Self, NewTask) {
        Self::with_config(
            arch,
            MmConfig::default(),
            rvisor_kernel_arch::CpuFeatures::default(),
        )
    }

    fn with_mm_config(arch: ArchKind, mm_config: MmConfig) -> (Self, NewTask) {
        Self::with_config(arch, mm_config, rvisor_kernel_arch::CpuFeatures::default())
    }

    fn with_guest_cpu(
        arch: ArchKind,
        guest_cpu: rvisor_kernel_arch::CpuFeatures,
    ) -> (Self, NewTask) {
        Self::with_config(arch, MmConfig::default(), guest_cpu)
    }

    fn with_config(
        arch: ArchKind,
        mm_config: MmConfig,
        guest_cpu: rvisor_kernel_arch::CpuFeatures,
    ) -> (Self, NewTask) {
        let _ = host_state();
        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::new());
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let platform = NullPlatform::new(arch);
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::clone(&pool),
                Arc::clone(&platform),
                mm_config,
            )
            .unwrap(),
        );
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
        let thread = quiescence.register();
        let root = MemFs::new(
            Arc::clone(&quiescence),
            &thread,
            Arc::clone(vfs.mem_store()),
        )
        .unwrap();
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let spawner = Arc::new(CaptureSpawner::default());
        let kernel = Kernel::new(KernelConfig {
            platform: platform as Arc<dyn Platform>,
            mm: Arc::clone(&mm) as Arc<dyn GuestMm>,
            tasks: Arc::clone(&tasks),
            vfs: Some(Arc::clone(&vfs)),
            net: None,
            spawner: Arc::clone(&spawner) as Arc<dyn TaskSpawner>,
            guest_cpu,
        });
        let as_handle = mm.create_address_space(&thread).unwrap();
        let SpawnedTask {
            owner,
            thread_group,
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
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let init = NewTask {
            owner,
            thread_group,
            address_space: as_handle,
            files: Some(FdTable::with_default_limit()),
            fs_ctx: Some(fs_ctx),
        };
        kernel.adopt_task_files(init.owner.handle(), init.files.as_ref().unwrap());
        let env = Self {
            arch,
            pool,
            tasks,
            mm,
            vfs,
            _root: root,
            kernel: Some(kernel),
            spawner,
            thread,
            deferred: DeferredList::new(),
            _quiescence: quiescence,
        };
        (env, init)
    }

    fn kernel(&self) -> &Arc<Kernel> {
        self.kernel.as_ref().unwrap()
    }

    fn nr(&self, name: &str) -> u64 {
        let (a, x) = match name {
            "clone" => (a64::SYS_CLONE, x64::SYS_CLONE),
            "clone3" => (a64::SYS_CLONE3, x64::SYS_CLONE3),
            "execve" => (a64::SYS_EXECVE, x64::SYS_EXECVE),
            "execveat" => (281, 322),
            "wait4" => (a64::SYS_WAIT4, x64::SYS_WAIT4),
            "waitid" => (95, x64::SYS_WAITID),
            "getpid" => (a64::SYS_GETPID, 39),
            "getppid" => (a64::SYS_GETPPID, x64::SYS_GETPPID),
            "gettid" => (a64::SYS_GETTID, x64::SYS_GETTID),
            "rt_sigaction" => (a64::SYS_RT_SIGACTION, 13),
            other => panic!("unknown syscall {other}"),
        };
        match self.arch {
            ArchKind::Arm64 => a,
            ArchKind::X86_64 => x,
        }
    }

    fn sys(&mut self, t: &mut NewTask, name: &str, args: [u64; 6]) -> SyscallOutcome {
        let nr = self.nr(name);
        let mut ctx = SyscallCtx {
            mm: self.mm.as_ref(),
            tasks: &self.tasks,
            owner: &mut t.owner,
            thread_group: t.thread_group,
            address_space: t.address_space,
            thread: &mut self.thread,
            deferred: &mut self.deferred,
            syscall_nr: nr,
            orig_arg0: args[0],
            fp_restored: false,
            fp_xstate: None,
            vfs: Some(&self.vfs),
            fd_table: t.files.as_ref(),
            fs_ctx: t.fs_ctx,
            net: None,
            kernel: self.kernel.as_ref(),
        };
        let a = SyscallArgs { args };
        let out = match self.arch {
            ArchKind::Arm64 => dispatch_syscall_arm64(nr as usize, &mut ctx, &a),
            ArchKind::X86_64 => dispatch_syscall_x86_64(nr as usize, &mut ctx, &a),
        };
        t.address_space = ctx.address_space;
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
        out
    }

    /// `clone(flags, stack, ptid, ctid, tls)` in the guest's own register order.
    fn clone(
        &mut self,
        t: &mut NewTask,
        flags: u64,
        stack: u64,
        ptid: u64,
        ctid: u64,
        tls: u64,
    ) -> SyscallOutcome {
        let args = match self.arch {
            ArchKind::Arm64 => [flags, stack, ptid, tls, ctid, 0],
            ArchKind::X86_64 => [flags, stack, ptid, ctid, tls, 0],
        };
        self.sys(t, "clone", args)
    }

    fn take_spawned(&self) -> NewTask {
        let mut v = self.spawner.spawned.lock().unwrap();
        assert_eq!(v.len(), 1, "exactly one task spawned");
        v.pop().unwrap()
    }

    fn mmap(&self, as_handle: Handle<AddressSpace>, len: u64, flags: u32) -> u64 {
        self.mm
            .mmap_anonymous_abi(
                &self.thread,
                as_handle,
                0,
                len,
                PROT_READ | PROT_WRITE,
                flags | MAP_ANONYMOUS,
            )
            .unwrap()
    }

    fn write(&self, as_handle: Handle<AddressSpace>, addr: u64, bytes: &[u8]) {
        self.mm.copy_out(as_handle, addr, bytes).unwrap();
    }

    fn read_u32(&self, as_handle: Handle<AddressSpace>, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        self.mm.copy_in(as_handle, addr, &mut b).unwrap();
        u32::from_le_bytes(b)
    }

    fn exit(&self, t: NewTask, exit: TaskExit) {
        self.kernel().finish_task(
            t.owner,
            t.thread_group,
            exit,
            t.files,
            t.fs_ctx,
            &self.thread,
        );
    }

    fn tid(&self, t: &NewTask) -> u32 {
        self.tasks
            .task_meta(&self.thread, t.owner.handle())
            .unwrap()
            .tid
    }

    fn put_file(&self, t: &NewTask, path: &[u8], bytes: &[u8]) {
        let files = t.files.as_ref().unwrap();
        let fd = self
            .vfs
            .open(
                &self.thread,
                t.fs_ctx.unwrap(),
                files,
                path,
                OpenFlags(OpenFlags::WRONLY.0 | OpenFlags::CREAT.0 | OpenFlags::TRUNC.0),
                0o755,
            )
            .unwrap();
        assert_eq!(
            self.vfs.write(&self.thread, files, fd, bytes).unwrap(),
            bytes.len()
        );
        self.vfs.close(&self.thread, files, fd).unwrap();
    }

    fn put_mode(&self, t: &NewTask, path: &[u8], bytes: &[u8], mode: u32) {
        self.put_file(t, path, bytes);
        self.vfs
            .chmod(&self.thread, t.fs_ctx.unwrap(), path, mode)
            .unwrap();
    }

    fn open(&self, t: &NewTask, path: &[u8], flags: OpenFlags) -> u64 {
        let files = t.files.as_ref().unwrap();
        let fd = self
            .vfs
            .open(&self.thread, t.fs_ctx.unwrap(), files, path, flags, 0)
            .unwrap();
        u64::from(fd)
    }

    fn c_string(&self, as_handle: Handle<AddressSpace>, addr: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = [0u8; 1];
            self.mm
                .copy_in(as_handle, addr + out.len() as u64, &mut b)
                .unwrap();
            if b[0] == 0 {
                return out;
            }
            out.push(b[0]);
        }
    }

    /// `execveat(dirfd, path, argv, [], flags)` with the strings in a fresh page of `t`.
    fn execveat(
        &mut self,
        t: &mut NewTask,
        dirfd: u64,
        path: &[u8],
        argv: &[&[u8]],
        flags: u64,
    ) -> SyscallOutcome {
        let page = self.mmap(t.address_space, PAGE, MAP_PRIVATE);
        let mut at = page + 0x100;
        let mut put = |env: &Self, s: &[u8]| {
            let addr = at;
            env.write(t.address_space, addr, &[s, b"\0"].concat());
            at += s.len() as u64 + 1;
            addr
        };
        let path = put(self, path);
        let ptrs: Vec<u64> = argv.iter().map(|a| put(self, a)).collect();
        for (i, p) in ptrs.iter().chain([&0]).enumerate() {
            self.write(t.address_space, page + 8 * i as u64, &p.to_le_bytes());
        }
        let envp = page + 8 * ptrs.len() as u64;
        self.sys(t, "execveat", [dirfd, path, page, envp, flags, 0])
    }

    /// `argv` and `AT_EXECFN` on the initial stack of the image `t` just exec'ed.
    fn exec_image(&self, t: &NewTask) -> (Vec<Vec<u8>>, Vec<u8>) {
        let a = t.address_space;
        let sp = self.tasks.general_regs(&t.owner).sp;
        let argv = (0..self.word(a, sp))
            .map(|i| self.c_string(a, self.word(a, sp + 8 + 8 * i)))
            .collect();
        let execfn = self.aux(t, 31).expect("AT_EXECFN missing");
        (argv, self.c_string(a, execfn))
    }

    fn word(&self, a: Handle<AddressSpace>, addr: u64) -> u64 {
        let mut b = [0u8; 8];
        self.mm.copy_in(a, addr, &mut b).unwrap();
        u64::from_le_bytes(b)
    }

    /// Value of auxv entry `key` on the initial stack of the image `t` just exec'ed.
    fn aux(&self, t: &NewTask, key: u64) -> Option<u64> {
        let a = t.address_space;
        let sp = self.tasks.general_regs(&t.owner).sp;
        let mut at = sp + 8 * (self.word(a, sp) + 2);
        while self.word(a, at) != 0 {
            at += 8;
        }
        at += 8;
        loop {
            match self.word(a, at) {
                0 => return None,
                k if k == key => return Some(self.word(a, at + 8)),
                _ => at += 16,
            }
        }
    }

    fn comm(&self, t: &NewTask) -> Vec<u8> {
        let comm = self.tasks.comm(t.owner.handle());
        comm.split(|&b| b == 0).next().unwrap().to_vec()
    }

    fn teardown(self, init: NewTask) {
        let init_tg = init.thread_group;
        self.exit(init, TaskExit::GroupExited(0));
        self.teardown_after_init(init_tg);
    }

    fn teardown_after_init(mut self, init_tg: Handle<rvisor_kernel_core::kind::ThreadGroup>) {
        for t in std::mem::take(&mut *self.spawner.spawned.lock().unwrap()) {
            self.exit(
                t,
                TaskExit::Signaled {
                    signo: SIGKILL,
                    core_dump: false,
                },
            );
        }
        let _ = self
            .tasks
            .reap_thread_group(init_tg, &self.thread, &mut self.deferred);
        self.tasks
            .drain_deferred_list(&mut self.deferred, &self.thread, |_| {});
        self.kernel = None;
        let pool = Arc::clone(&self.pool);
        drop(self);
        assert_eq!(pool.live_frames(), 0, "frames leaked after teardown");
    }
}

fn ret(out: SyscallOutcome) -> u64 {
    match out {
        SyscallOutcome::Return(v) => v,
        other => panic!("expected Return, got {other:?}"),
    }
}

// ============================================================================
// Platform-free: fork / clone / wait4 / waitid / execve
// ============================================================================

#[test]
fn fork_cow_isolates_private_pages_and_keeps_map_shared_shared() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let priv_va = env.mmap(init.address_space, 2 * PAGE, MAP_PRIVATE);
        let shared_va = env.mmap(init.address_space, PAGE, MAP_SHARED);
        env.write(init.address_space, priv_va, &0xAAu32.to_le_bytes());
        // Caught SIGCHLD, so the child's exit queues it (SIG_DFL would discard it).
        env.tasks
            .sigaction(
                init.thread_group,
                SIGCHLD,
                Some(KernelSigAction {
                    handler: 0x40_1000,
                    ..KernelSigAction::default()
                }),
                &env.thread,
            )
            .unwrap();
        let parent_pc = env.tasks.general_regs(&init.owner).pc;

        let child_tid = ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0)) as u32;
        let mut child = env.take_spawned();
        assert_eq!(env.tid(&child), child_tid);
        assert_ne!(
            child.address_space, init.address_space,
            "fork copies the address space"
        );
        assert_ne!(child.thread_group, init.thread_group);
        let regs = *env.tasks.general_regs(&child.owner);
        assert_eq!(regs.x[0], 0, "child sees clone() == 0");
        assert_eq!(regs.pc, parent_pc);

        // Writes after fork stay private in both directions, including first-touch pages.
        env.write(init.address_space, priv_va, &0xBBu32.to_le_bytes());
        assert_eq!(env.read_u32(child.address_space, priv_va), 0xAA);
        env.write(child.address_space, priv_va + PAGE, &0xCCu32.to_le_bytes());
        assert_eq!(env.read_u32(init.address_space, priv_va + PAGE), 0);
        assert_eq!(env.read_u32(init.address_space, priv_va), 0xBB);
        // MAP_SHARED stays shared.
        env.write(child.address_space, shared_va, &0xDDu32.to_le_bytes());
        assert_eq!(env.read_u32(init.address_space, shared_va), 0xDD);

        assert_eq!(
            ret(env.sys(&mut child, "getppid", [0; 6])),
            u64::from(env.tid(&init))
        );
        assert_eq!(
            ret(env.sys(&mut child, "getpid", [0; 6])),
            u64::from(child_tid)
        );

        env.exit(child, TaskExit::Exited(3));
        let pending = env.tasks.pending_signals(&init.owner, &env.thread);
        assert!(pending.contains(SIGCHLD), "parent got SIGCHLD");

        let status_va = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        assert_eq!(
            ret(env.sys(&mut init, "wait4", [u64::MAX, status_va, 0, 0, 0, 0])),
            u64::from(child_tid)
        );
        assert_eq!(env.read_u32(init.address_space, status_va), 3 << 8);
        assert_eq!(
            env.sys(&mut init, "wait4", [u64::MAX, status_va, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ECHILD)
        );
        env.teardown(init);
    }
}

#[test]
fn kill_all_publishes_sigkill_to_every_group_before_tasks_run() {
    let (mut env, mut init) = Env::new(ArchKind::X86_64);
    ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
    let mut child = env.take_spawned();
    let flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD;
    ret(env.clone(&mut child, flags, 0x8000, 0, 0, 0));
    let sibling = env.take_spawned();
    assert_ne!(child.thread_group, init.thread_group);
    assert_eq!(child.thread_group, sibling.thread_group);

    env.kernel().kill_all(&env.thread);
    let status = env.tasks.thread_group_exit_status(init.thread_group);
    for task in [&init, &child, &sibling] {
        assert!(env.tasks.is_group_exiting(task.thread_group));
        assert_eq!(
            env.tasks.thread_group_exit_status(task.thread_group),
            status
        );
    }
    let child_exit = env.kernel().watch_supervised_exit(child.thread_group);
    env.exit(sibling, TaskExit::Exited(0));
    env.exit(child, TaskExit::Exited(0));
    let killed = TaskExit::Signaled {
        signo: SIGKILL,
        core_dump: false,
    };
    assert_eq!(child_exit.try_recv().unwrap(), killed);
    env.teardown(init);
}

/// A fork that was already under way when `kill_all` scanned publishes its child afterwards,
/// in a group the scan never saw. The child must not reach the platform.
#[test]
fn process_forked_after_kill_all_never_runs() {
    let (mut env, mut init) = Env::new(ArchKind::X86_64);
    env.kernel().kill_all(&env.thread);
    ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
    let child = env.take_spawned();
    assert!(!env.tasks.is_group_exiting(child.thread_group));
    let mut thread = env._quiescence.register();
    let exit = run_guest_task(env.kernel(), child, VcpuId(9), &mut thread);
    let killed = TaskExit::Signaled {
        signo: SIGKILL,
        core_dump: false,
    };
    assert!(matches!(exit, Ok(e) if e == killed), "{exit:?}");
    assert!(env.kernel().fatal_error().is_none());
    assert!(env.kernel().vcpus().is_empty());
    drop(thread);
    env.teardown(init);
}

/// `kill_all` is held after its scan, at its first group. In a group it has not reached, the
/// one thread the scan saw creates a sibling and exits: the scan's handle is stale and the
/// group is never marked. The sibling must still not reach the platform.
#[test]
fn thread_created_during_kill_all_never_runs() {
    use rvisor_kernel_core::kind::ThreadGroup;
    use rvisor_kernel_task::SignalFdNotifier;
    use std::sync::mpsc;

    type Gate = (mpsc::Sender<Handle<ThreadGroup>>, mpsc::Receiver<()>);
    struct Pause(Mutex<Option<Gate>>);
    impl SignalFdNotifier for Pause {
        fn on_signal_queued(
            &self,
            tg: Handle<ThreadGroup>,
            _: Option<Handle<Task>>,
            signo: i32,
            _: &RegisteredThread,
        ) {
            if signo != SIGKILL {
                return;
            }
            let gate = self.0.lock().unwrap().take();
            if let Some((marked, resume)) = gate {
                marked.send(tg).unwrap();
                assert_ne!(
                    resume.recv_timeout(Duration::from_secs(10)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
            }
        }
    }

    let (mut env, mut init) = Env::new(ArchKind::X86_64);
    ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
    let a = env.take_spawned();
    ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
    let b = env.take_spawned();
    let (marked_tx, marked_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let pause: Arc<dyn SignalFdNotifier> =
        Arc::new(Pause(Mutex::new(Some((marked_tx, resume_rx)))));
    env.tasks.set_signalfd_notifier(Arc::downgrade(&pause));
    let (kernel, domain) = (Arc::clone(env.kernel()), Arc::clone(&env._quiescence));
    let scan = std::thread::spawn(move || kernel.kill_all(&domain.register()));
    let marked = marked_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    // Init's group may be the first; either child's is then still unmarked.
    let (mut t, spare) = if marked == a.thread_group {
        (b, a)
    } else {
        (a, b)
    };
    assert!(!env.tasks.is_group_exiting(t.thread_group));
    let seen = t.owner.handle();
    let flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD;
    ret(env.clone(&mut t, flags, 0x8000, 0, 0, 0));
    let t2 = env.take_spawned();
    assert_eq!(t2.thread_group, t.thread_group);
    env.exit(t, TaskExit::Exited(3));
    assert!(env.tasks.task_meta(&env.thread, seen).is_none());
    assert!(!env.tasks.is_group_exiting(t2.thread_group));
    let mut thread = env._quiescence.register();
    let exit = run_guest_task(env.kernel(), t2, VcpuId(9), &mut thread);
    let _ = resume_tx.send(());
    scan.join().unwrap();
    let killed = TaskExit::Signaled {
        signo: SIGKILL,
        core_dump: false,
    };
    assert!(matches!(exit, Ok(e) if e == killed), "{exit:?}");
    assert!(env.kernel().fatal_error().is_none());
    assert!(env.kernel().vcpus().is_empty());
    drop(thread);
    drop(pause);
    env.exit(spare, TaskExit::Exited(0));
    env.teardown(init);
}

#[test]
fn clone_thread_shares_address_space_and_sets_tids() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let page = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        let (ptid, ctid, stack, tls) = (page, page + 8, page + 0x800, 0x7000_1000u64);
        env.write(init.address_space, ctid, &0xFFFF_FFFFu32.to_le_bytes());
        let flags = CLONE_VM
            | CLONE_FS
            | CLONE_FILES
            | CLONE_SIGHAND
            | CLONE_THREAD
            | CLONE_SETTLS
            | CLONE_PARENT_SETTID
            | CLONE_CHILD_SETTID
            | CLONE_CHILD_CLEARTID;
        let tid = ret(env.clone(&mut init, flags, stack, ptid, ctid, tls)) as u32;
        let mut child = env.take_spawned();

        assert_eq!(child.address_space, init.address_space);
        assert_eq!(child.thread_group, init.thread_group);
        assert_eq!(env.mm.refcount(init.address_space), Some(2));
        assert!(Arc::ptr_eq(
            child.files.as_ref().unwrap(),
            init.files.as_ref().unwrap()
        ));
        assert_eq!(env.read_u32(init.address_space, ptid), tid);
        assert_eq!(env.read_u32(init.address_space, ctid), tid);
        let regs = *env.tasks.general_regs(&child.owner);
        assert_eq!((regs.x[0], regs.sp, regs.tpidr_el0), (0, stack, tls));
        assert_eq!(ret(env.sys(&mut child, "gettid", [0; 6])), u64::from(tid));
        assert_eq!(
            ret(env.sys(&mut child, "getpid", [0; 6])),
            u64::from(env.tid(&init))
        );

        env.exit(child, TaskExit::Exited(0));
        assert_eq!(
            env.read_u32(init.address_space, ctid),
            0,
            "CLONE_CHILD_CLEARTID cleared"
        );
        assert_eq!(env.mm.refcount(init.address_space), Some(1));
        assert!(
            !env.tasks
                .pending_signals(&init.owner, &env.thread)
                .contains(SIGCHLD),
            "thread exit sends no SIGCHLD"
        );
        env.teardown(init);
    }
}

/// musl's `pthread_join` and Linux's `mm_release` use non-private futex ops on
/// the `CLONE_CHILD_CLEARTID` word; the exit-path wake must reach such a waiter.
#[test]
fn thread_exit_wakes_non_private_futex_wait_on_cleartid() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let page = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        let ctid = page + 16;
        let flags = CLONE_VM
            | CLONE_FS
            | CLONE_FILES
            | CLONE_SIGHAND
            | CLONE_THREAD
            | CLONE_CHILD_SETTID
            | CLONE_CHILD_CLEARTID;
        let tid = ret(env.clone(&mut init, flags, page + 0x800, 0, ctid, 0)) as u32;
        let child = env.take_spawned();
        let futex_nr = match arch {
            ArchKind::Arm64 => a64::SYS_FUTEX,
            ArchKind::X86_64 => x64::SYS_FUTEX,
        };
        let key = FutexKey::SharedPrivate {
            address_space: init.address_space,
            uaddr: ctid,
        };
        std::thread::scope(|s| {
            let env_ref = &env;
            let init_ref = &mut init;
            let waiter = s.spawn(move || {
                let mut thread = env_ref._quiescence.register();
                let mut deferred = DeferredList::new();
                let mut ctx = SyscallCtx {
                    mm: env_ref.mm.as_ref(),
                    tasks: &env_ref.tasks,
                    owner: &mut init_ref.owner,
                    thread_group: init_ref.thread_group,
                    address_space: init_ref.address_space,
                    thread: &mut thread,
                    deferred: &mut deferred,
                    syscall_nr: futex_nr,
                    orig_arg0: ctid,
                    fp_restored: false,
                    fp_xstate: None,
                    vfs: None,
                    fd_table: None,
                    fs_ctx: None,
                    net: None,
                    kernel: env_ref.kernel.as_ref(),
                };
                // FUTEX_WAIT (0) without FUTEX_PRIVATE_FLAG, no timeout.
                let a = SyscallArgs {
                    args: [ctid, 0, u64::from(tid), 0, 0, 0],
                };
                match arch {
                    ArchKind::Arm64 => dispatch_syscall_arm64(futex_nr as usize, &mut ctx, &a),
                    ArchKind::X86_64 => dispatch_syscall_x86_64(futex_nr as usize, &mut ctx, &a),
                }
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            // Not `live_waiter_count`: it counts the waiter row before the waiter has
            // checked the word, and an exit in that window is a correct EAGAIN.
            while env_ref.tasks.futex_table().queued_waiters(key) == 0 {
                assert!(Instant::now() < deadline, "waiter never queued");
                std::thread::sleep(Duration::from_millis(1));
            }
            env_ref.exit(child, TaskExit::Exited(0));
            assert_eq!(
                waiter.join().unwrap(),
                SyscallOutcome::Return(0),
                "{arch:?}"
            );
        });
        assert_eq!(env.read_u32(init.address_space, ctid), 0);
        env.teardown(init);
    }
}

#[test]
fn clone_rejects_invalid_flags_and_clone3_sizes() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        for flags in [
            CLONE_THREAD | CLONE_VM,
            CLONE_SIGHAND,
            CLONE_NEWNS | SIGCHLD as u64,
        ] {
            assert_eq!(
                env.clone(&mut init, flags, 0, 0, 0, 0),
                SyscallOutcome::Error(Errno::EINVAL),
                "{arch:?} flags {flags:#x}"
            );
        }
        if arch == ArchKind::X86_64 {
            // gVisor `CloneTest.NonCanonicalTLS`: Linux `ARCH_SET_FS` refuses it.
            assert_eq!(
                env.clone(&mut init, CLONE_SETTLS | SIGCHLD as u64, 0, 0, 0, 1 << 63),
                SyscallOutcome::Error(Errno::EPERM)
            );
            assert!(env.spawner.spawned.lock().unwrap().is_empty());
        }
        let args_va = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        assert_eq!(
            env.sys(&mut init, "clone3", [args_va, 8, 0, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        // clone3 { exit_signal = SIGCHLD } forks.
        env.write(
            init.address_space,
            args_va + 32,
            &(SIGCHLD as u64).to_le_bytes(),
        );
        let tid = ret(env.sys(&mut init, "clone3", [args_va, 64, 0, 0, 0, 0]));
        let child = env.take_spawned();
        assert_eq!(u64::from(env.tid(&child)), tid);
        assert_ne!(child.address_space, init.address_space);
        env.exit(child, TaskExit::Exited(0));
        assert_eq!(ret(env.sys(&mut init, "wait4", [tid, 0, 0, 0, 0, 0])), tid);
        assert!(env.spawner.spawned.lock().unwrap().is_empty());

        let saved = env.kernel.take();
        assert_eq!(
            env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0),
            SyscallOutcome::Error(Errno::ENOSYS),
            "clone needs a Kernel"
        );
        env.kernel = saved;
        env.teardown(init);
    }
}

#[test]
fn group_exit_recorded_before_a_plain_exit_is_what_wait_and_the_supervisor_see() {
    let killed = group_exit_signaled(SIGKILL, false);
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let page = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        let pid = ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
        let child = env.take_spawned();
        env.tasks.initiate_group_exit(child.thread_group, killed);
        env.exit(child, TaskExit::Exited(3));
        assert_eq!(
            ret(env.sys(&mut init, "wait4", [pid, page, 0, 0, 0, 0])),
            pid
        );
        assert_eq!(env.read_u32(init.address_space, page), SIGKILL as u32);

        let init_tg = init.thread_group;
        env.tasks.initiate_group_exit(init_tg, killed);
        env.exit(init, TaskExit::Exited(3));
        assert_eq!(
            env.kernel().init_exit(),
            Some(TaskExit::Signaled {
                signo: SIGKILL,
                core_dump: false
            })
        );
        env.teardown_after_init(init_tg);
    }
}

#[test]
fn wait_wnohang_reparents_orphans_to_init_and_waitid_reports_siginfo() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let init_pid = env.tid(&init);
        let page = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        assert_eq!(
            env.sys(
                &mut init,
                "wait4",
                [u64::MAX, 0, u64::from(WNOHANG), 0, 0, 0]
            ),
            SyscallOutcome::Error(Errno::ECHILD)
        );

        let a_pid = ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
        let mut a = env.take_spawned();
        assert_eq!(
            env.sys(
                &mut init,
                "wait4",
                [u64::MAX, 0, u64::from(WNOHANG), 0, 0, 0]
            ),
            SyscallOutcome::Return(0)
        );
        let g_pid = ret(env.clone(&mut a, SIGCHLD as u64, 0, 0, 0, 0));
        let mut g = env.take_spawned();
        assert_eq!(ret(env.sys(&mut g, "getppid", [0; 6])), a_pid);

        env.exit(a, TaskExit::GroupExited(4));
        assert_eq!(
            ret(env.sys(&mut g, "getppid", [0; 6])),
            u64::from(init_pid),
            "orphan reparented to init"
        );
        env.exit(
            g,
            TaskExit::Signaled {
                signo: SIGUSR1,
                core_dump: false,
            },
        );

        // waitid(P_PID, a, WEXITED | WNOWAIT) leaves `a` waitable.
        const WEXITED: u64 = 4;
        const WNOWAIT: u64 = 0x0100_0000;
        assert_eq!(
            ret(env.sys(
                &mut init,
                "waitid",
                [1, a_pid, page, WEXITED | WNOWAIT, 0, 0]
            )),
            0
        );
        assert_eq!(env.read_u32(init.address_space, page), SIGCHLD as u32);
        assert_eq!(env.read_u32(init.address_space, page + 8), 1, "CLD_EXITED");
        assert_eq!(
            u64::from(env.read_u32(init.address_space, page + 16)),
            a_pid
        );
        assert_eq!(env.read_u32(init.address_space, page + 24), 4);
        assert_eq!(
            ret(env.sys(&mut init, "wait4", [a_pid, page, 0, 0, 0, 0])),
            a_pid
        );
        assert_eq!(env.read_u32(init.address_space, page), 4 << 8);
        assert_eq!(
            ret(env.sys(&mut init, "waitid", [0, 0, page, WEXITED, 0, 0])),
            0
        );
        assert_eq!(
            u64::from(env.read_u32(init.address_space, page + 16)),
            g_pid
        );
        assert_eq!(env.read_u32(init.address_space, page + 8), 2, "CLD_KILLED");
        assert_eq!(env.read_u32(init.address_space, page + 24), SIGUSR1 as u32);
        assert_eq!(
            env.sys(&mut init, "waitid", [0, 0, page, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EINVAL)
        );
        env.teardown(init);
    }
}

/// gVisor `WaitSpecificChildTest.{CloneNoSIGCHLD,CloneWCLONE,ForkWCLONE,SiblingChildrenWNOTHREAD}`
/// and `WaitTest.WaitidNoWEXITED`; Linux `eligible_child`, `wait_task_zombie`, `reparent_leader`.
#[test]
fn wait_selects_children_by_exit_signal_thread_and_state() {
    const WEXITED: u64 = 4;
    const WSTOPPED: u64 = 2;
    const WNOWAIT: u64 = 0x0100_0000;
    const WNOTHREAD: u64 = 0x2000_0000;
    const WALL: u64 = 0x4000_0000;
    const WCLONE: u64 = 0x8000_0000;
    let wnohang = u64::from(WNOHANG);
    let sigchld = SIGCHLD as u64;
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let wait4 = |env: &mut Env, t: &mut NewTask, pid: u64, options: u64| {
            env.sys(t, "wait4", [pid, 0, options, 0, 0, 0])
        };
        let echild = SyscallOutcome::Error(Errno::ECHILD);

        let quiet = ret(env.clone(&mut init, 0, 0, 0, 0, 0));
        let q = env.take_spawned();
        let forked = ret(env.clone(&mut init, sigchld, 0, 0, 0, 0));
        let f = env.take_spawned();
        env.exit(q, TaskExit::GroupExited(1));
        env.exit(f, TaskExit::GroupExited(2));
        assert_eq!(wait4(&mut env, &mut init, quiet, 0), echild, "clone child");
        assert_eq!(wait4(&mut env, &mut init, forked, wnohang | WCLONE), echild);
        assert_eq!(
            env.sys(&mut init, "waitid", [0, 0, 0, WSTOPPED, 0, 0]),
            echild,
            "zombies only count for WEXITED"
        );
        assert_eq!(ret(wait4(&mut env, &mut init, quiet, WCLONE)), quiet);
        assert_eq!(ret(wait4(&mut env, &mut init, u64::MAX, WALL)), forked);
        assert_eq!(wait4(&mut env, &mut init, u64::MAX, WALL | wnohang), echild);

        let threads = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD;
        ret(env.clone(&mut init, threads, 0, 0, 0, 0));
        let mut t = env.take_spawned();
        let mine = ret(env.clone(&mut t, sigchld, 0, 0, 0, 0));
        let c = env.take_spawned();
        env.exit(c, TaskExit::GroupExited(0));
        assert_eq!(wait4(&mut env, &mut init, mine, WNOTHREAD), echild);
        assert_eq!(ret(wait4(&mut env, &mut t, mine, WNOTHREAD)), mine);
        let left = ret(env.clone(&mut t, sigchld, 0, 0, 0, 0));
        let c = env.take_spawned();
        env.exit(c, TaskExit::GroupExited(0));
        env.exit(t, TaskExit::Exited(0));
        assert_eq!(
            ret(wait4(&mut env, &mut init, left, WNOTHREAD)),
            left,
            "a child of an exited thread is any thread's"
        );

        let p_pid = ret(env.clone(&mut init, sigchld, 0, 0, 0, 0));
        let mut p = env.take_spawned();
        let orphan = ret(env.clone(&mut p, 0, 0, 0, 0, 0));
        let o = env.take_spawned();
        env.exit(p, TaskExit::GroupExited(0));
        assert_eq!(ret(wait4(&mut env, &mut init, p_pid, 0)), p_pid);
        env.exit(o, TaskExit::GroupExited(0));
        assert_eq!(
            ret(wait4(&mut env, &mut init, orphan, 0)),
            orphan,
            "a reparented child reports with SIGCHLD"
        );

        for (options, want) in [(WNOWAIT, Errno::EINVAL), (WEXITED, Errno::EINVAL)] {
            assert_eq!(
                wait4(&mut env, &mut init, u64::MAX, options),
                SyscallOutcome::Error(want)
            );
        }
        assert_eq!(
            wait4(&mut env, &mut init, i32::MIN as u32 as u64, 0),
            SyscallOutcome::Error(Errno::ESRCH)
        );
        env.teardown(init);
    }
}

#[test]
fn fd_owner_failed_spawn_and_discard_before_run() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/file", b"");
        let fd = env.open(&init, b"/file", OpenFlags::RDONLY) as u32;
        env.spawner.refuse.store(true, Ordering::Relaxed);
        assert_eq!(
            env.clone(&mut init, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0),
            SyscallOutcome::Error(Errno::EAGAIN)
        );
        let files = init.files.as_ref().unwrap();
        assert_eq!(env.kernel().fd_table_users(files), 1);
        assert_eq!(files.get_fd_flags(fd), Ok(0));

        ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
        let child = env.take_spawned();
        let handle = child.owner.handle();
        let copy = env.kernel().task_fd_table(handle).unwrap();
        env.kernel().discard_task(child, &env.thread);
        assert!(env.kernel().task_fd_table(handle).is_none());
        assert_eq!(env.kernel().fd_table_users(&copy), 0);
        assert_eq!(copy.get_fd_flags(fd), Err(Errno::EBADF));
        assert_eq!(init.files.as_ref().unwrap().get_fd_flags(fd), Ok(0));
        env.teardown(init);
    }
}

#[test]
fn fd_owner_parent_exits_before_shared_child_starts() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
        let mut parent = env.take_spawned();
        let fd = env.open(&parent, b"/file", OpenFlags::CREAT) as u32;
        let files = Arc::clone(parent.files.as_ref().unwrap());
        ret(env.clone(&mut parent, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        env.exit(parent, TaskExit::Exited(0));

        let child = env.take_spawned();
        assert!(Arc::ptr_eq(&files, child.files.as_ref().unwrap()));
        assert_eq!(files.get_fd_flags(fd), Ok(0), "at child entry");
        env.exit(child, TaskExit::Exited(0));
        assert_eq!(files.get_fd_flags(fd), Err(Errno::EBADF));
        env.teardown(init);
    }
}

#[test]
fn fd_owner_peer_exit_closes_displaced_pipe_writer() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/prog", &proc_model_fixture(arch));
        let pid = ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
        let mut survivor = env.take_spawned();
        ret(env.clone(&mut survivor, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let writer = env.take_spawned();
        let shared = writer.files.as_ref().unwrap();
        let (r, w) = env
            .vfs
            .create_pipe(&env.thread, shared, OpenFlags::NONBLOCK.bits())
            .unwrap();
        shared
            .set_fd_flags(w, rvisor_kernel_fs::FD_CLOEXEC)
            .unwrap();
        assert_eq!(
            env.execveat(&mut survivor, AT_FDCWD, b"/prog", &[b"/prog"], 0),
            SyscallOutcome::NoWriteReturn
        );
        let active = env.vfs.proc_files(pid as u32).unwrap();
        assert_eq!(active.get_fd_flags(w), Err(Errno::EBADF));
        assert_eq!(
            env.vfs.read(&env.thread, &active, r, &mut [0]),
            Err(Errno::EAGAIN)
        );
        env.exit(writer, TaskExit::Exited(0));
        assert_eq!(env.vfs.read(&env.thread, &active, r, &mut [0]), Ok(0));
        env.exit(survivor, TaskExit::Exited(0));
        env.teardown(init);
    }
}

#[test]
fn exec_drops_the_queued_pipe_right_with_the_cloexec_sockets() {
    use rvisor_kernel_fs::{OpenFileTarget, VfsSnapshot};
    use rvisor_kernel_net::abi::{AF_UNIX, MsgFlags, PeerCredentials, SOCK_DGRAM};
    use rvisor_kernel_net::addr::JobId;
    use rvisor_kernel_net::sockabi::SOCK_CLOEXEC;
    use rvisor_kernel_net::vfs_seam::{NetSubsystem, SendMsgControl};

    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/prog", &proc_model_fixture(arch));
        let net = NetSubsystem::new_default(JobId::new(1, 1));
        net.register_with_vfs(&env.vfs);
        let files = Arc::clone(init.files.as_ref().unwrap());
        let (r, w) = env.vfs.create_pipe(&env.thread, &files, 0).unwrap();
        let (tx, _) = net
            .socketpair(
                &env.vfs,
                &env.thread,
                &files,
                AF_UNIX as i32,
                SOCK_DGRAM | SOCK_CLOEXEC,
                0,
            )
            .unwrap();
        let right = files
            .list_open_fds()
            .into_iter()
            .find(|&(fd, _)| fd == r)
            .unwrap()
            .1;
        assert_eq!(
            net.sendmsg(
                &env.vfs,
                &env.thread,
                &files,
                tx,
                b"x",
                None,
                &SendMsgControl {
                    rights_fds: vec![r as i32],
                    ..Default::default()
                },
                MsgFlags::EMPTY,
                PeerCredentials::new(1, 0, 0)
            ),
            Ok(1)
        );

        let inflight = |env: &Env| {
            env.vfs
                .file_table()
                .pin_counts(&env.thread.pin(), right)
                .unwrap()
                .inflight_count
        };
        let pid = ret(env.clone(&mut init, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        env.exit(env.take_spawned(), TaskExit::Exited(0));
        assert_eq!(ret(env.sys(&mut init, "wait4", [pid, 0, 0, 0, 0, 0])), pid);
        assert_eq!(inflight(&env), 1);
        assert_eq!(
            env.execveat(&mut init, AT_FDCWD, b"/prog", &[b"/prog"], 0),
            SyscallOutcome::NoWriteReturn
        );
        assert_eq!(net.unix().live_count(), 0);
        assert_eq!(inflight(&env), 0);
        let active = env.kernel().task_fd_table(init.owner.handle()).unwrap();
        let snap = VfsSnapshot::capture(
            &env.vfs,
            &env.thread,
            &[(1, init.fs_ctx.unwrap())],
            &[(1, &active)],
        )
        .unwrap();
        assert_eq!(
            snap.fd_tables[0]
                .entries
                .iter()
                .map(|e| e.fd)
                .collect::<Vec<_>>(),
            [r, w]
        );
        assert!(
            snap.open_files
                .iter()
                .all(|f| matches!(f.target, OpenFileTarget::Pipe { .. }))
        );
        env.teardown(init);
    }
}

#[test]
fn fd_owner_reader_across_last_exit_observes_eof() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/prog", &proc_model_fixture(arch));
        let pid = ret(env.clone(&mut init, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let mut child = env.take_spawned();
        assert_eq!(
            env.execveat(&mut child, AT_FDCWD, b"/prog", &[b"/prog"], 0),
            SyscallOutcome::NoWriteReturn
        );
        let snapshot = env.kernel().task_fd_table(child.owner.handle()).unwrap();
        let proc = env.vfs.proc_files(pid as u32).unwrap();
        let (reader, writer) = env
            .vfs
            .create_pipe_files(&env.thread, OpenFlags::NONBLOCK.bits())
            .unwrap();
        let r = init
            .files
            .as_ref()
            .unwrap()
            .alloc_fd(reader.handle(), false)
            .unwrap();
        snapshot.alloc_fd(writer.handle(), false).unwrap();
        env.exit(child, TaskExit::Exited(0));
        assert_eq!(
            env.vfs
                .read(&env.thread, init.files.as_ref().unwrap(), r, &mut [0]),
            Ok(0)
        );
        assert!(snapshot.list_open_fds().is_empty());
        assert!(proc.list_open_fds().is_empty());
        env.teardown(init);
    }
}

#[test]
fn fd_owner_exec_by_another_thread_preserves_peer_cloexec() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/prog", &proc_model_fixture(arch));
        let fd = env.open(&init, b"/prog", OpenFlags::CLOEXEC) as u32;
        let page = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        env.write(init.address_space, page, b"/prog\0");
        ret(env.clone(
            &mut init,
            CLONE_FILES | CLONE_THREAD | CLONE_VM | CLONE_SIGHAND,
            page + 0x800,
            0,
            0,
            0,
        ));
        let mut sibling = env.take_spawned();
        ret(env.clone(&mut sibling, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let peer = env.take_spawned();
        assert_eq!(
            exec_with_existing_sibling(&mut env, &mut init, page, sibling, || Ok(())),
            SyscallOutcome::NoWriteReturn
        );
        assert_eq!(
            peer.files.as_ref().unwrap().get_fd_flags(fd),
            Ok(rvisor_kernel_fs::FD_CLOEXEC)
        );
        env.exit(peer, TaskExit::Exited(0));
        env.teardown(init);
    }
}

#[test]
fn fd_owner_restored_processes_copy_on_first_exec() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/prog", &proc_model_fixture(arch));
        let fd = env.open(&init, b"/prog", OpenFlags::CLOEXEC) as u32;
        let handles = env
            .tasks
            .task_handles(&env.thread, init.owner.handle())
            .unwrap();
        let space = env
            .mm
            .fork_address_space(&env.thread, init.address_space)
            .unwrap();
        let peer = env
            .tasks
            .spawn_exec_process(
                &env.thread,
                TaskHandleSet {
                    address_space: space,
                    ..handles
                },
            )
            .unwrap();
        let peer = NewTask {
            owner: peer.owner,
            thread_group: peer.thread_group,
            address_space: space,
            files: init.files.clone(),
            fs_ctx: None,
        };
        assert!(env.kernel().spawn(peer).is_ok());
        let peer = env.take_spawned();
        assert_eq!(
            env.execveat(&mut init, AT_FDCWD, b"/prog", &[b"/prog"], 0),
            SyscallOutcome::NoWriteReturn
        );
        assert_eq!(
            peer.files.as_ref().unwrap().get_fd_flags(fd),
            Ok(rvisor_kernel_fs::FD_CLOEXEC)
        );
        env.exit(peer, TaskExit::Exited(0));
        env.teardown(init);
    }
}

#[test]
fn task_fd_table_after_exec_unshares_files() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/prog", &proc_model_fixture(arch));
        env.open(&init, b"/prog", OpenFlags::CLOEXEC);
        let closed = env.open(&init, b"/prog", OpenFlags::CLOEXEC) as u32;
        let shared = init.files.as_ref().unwrap().list_open_fds();
        let pid = ret(env.clone(&mut init, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let mut child = env.take_spawned();
        assert_eq!(
            env.execveat(&mut child, AT_FDCWD, b"/prog", &[b"/prog"], 0),
            SyscallOutcome::NoWriteReturn
        );
        child.files = env.vfs.proc_files(pid as u32);
        let opened = env.open(&child, b"/prog", OpenFlags::RDONLY) as u32;
        {
            let table = env
                .kernel()
                .task_fd_table(child.owner.handle())
                .expect("post-exec table");
            assert_eq!(table.get_fd_flags(closed), Err(Errno::EBADF));
            assert_eq!(table.get_fd_flags(opened), Ok(0));
            assert_eq!(
                table.list_open_fds(),
                child.files.as_ref().unwrap().list_open_fds()
            );
        }
        let parent = init.files.as_ref().unwrap();
        assert_eq!(parent.list_open_fds(), shared);
        assert_ne!(parent.get_fd_flags(opened).unwrap(), 0);
        assert_ne!(parent.get_fd_flags(closed).unwrap(), 0);
        env.exit(child, TaskExit::GroupExited(0));
        env.teardown(init);
    }
}

#[test]
fn execve_replaces_image_resets_handlers_and_closes_cloexec() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let elf = proc_model_fixture(arch);
        env.put_file(&init, b"/proc-model", &elf);
        env.put_file(&init, b"/not-elf", b"not an executable\n");

        let files = Arc::clone(init.files.as_ref().unwrap());
        let open = |flags: OpenFlags| {
            env.vfs
                .open(
                    &env.thread,
                    init.fs_ctx.unwrap(),
                    &files,
                    b"/not-elf",
                    flags,
                    0,
                )
                .unwrap()
        };
        let keep_fd = open(OpenFlags::RDONLY);
        let cloexec_fd = open(OpenFlags(OpenFlags::RDONLY.0 | OpenFlags::CLOEXEC.0));

        let page = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        let act = |handler: u64| {
            let mut b = [0u8; 32];
            b[0..8].copy_from_slice(&handler.to_le_bytes());
            b
        };
        env.write(init.address_space, page, &act(0x40_1000));
        assert_eq!(
            ret(env.sys(
                &mut init,
                "rt_sigaction",
                [SIGUSR1 as u64, page, 0, 8, 0, 0]
            )),
            0
        );
        env.write(init.address_space, page, &act(SIG_IGN));
        assert_eq!(
            ret(env.sys(
                &mut init,
                "rt_sigaction",
                [SIGUSR2 as u64, page, 0, 8, 0, 0]
            )),
            0
        );

        // path, argv = [path, "x"], envp = ["A=1"]
        let (path, s_x, s_env, argv, envp) = (
            page + 0x100,
            page + 0x200,
            page + 0x300,
            page + 0x400,
            page + 0x500,
        );
        env.write(init.address_space, path, b"/proc-model\0");
        env.write(init.address_space, s_x, b"x\0");
        env.write(init.address_space, s_env, b"A=1\0");
        for (i, p) in [path, s_x, 0].into_iter().enumerate() {
            env.write(init.address_space, argv + 8 * i as u64, &p.to_le_bytes());
        }
        for (i, p) in [s_env, 0].into_iter().enumerate() {
            env.write(init.address_space, envp + 8 * i as u64, &p.to_le_bytes());
        }

        assert_eq!(
            env.sys(&mut init, "execve", [0x10, argv, envp, 0, 0, 0]),
            SyscallOutcome::Error(Errno::EFAULT)
        );
        env.write(init.address_space, page + 0x900, b"/missing\0");
        assert_eq!(
            env.sys(&mut init, "execve", [page + 0x900, argv, envp, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ENOENT)
        );
        env.write(init.address_space, page + 0x900, b"/not-elf\0");
        assert_eq!(
            env.sys(&mut init, "execve", [page + 0x900, argv, envp, 0, 0, 0]),
            SyscallOutcome::Error(Errno::ENOEXEC)
        );

        let old_as = init.address_space;
        let frames_before = env.pool.live_frames();
        assert_eq!(
            env.sys(&mut init, "execve", [path, argv, envp, 0, 0, 0]),
            SyscallOutcome::NoWriteReturn
        );
        assert_ne!(init.address_space, old_as);
        assert_eq!(env.mm.refcount(old_as), None, "old image released");
        assert_eq!(
            env.tasks
                .task_handles(&env.thread, init.owner.handle())
                .unwrap()
                .address_space,
            init.address_space
        );
        assert!(env.pool.live_frames() > 0 && env.pool.live_frames() != frames_before);

        let regs = *env.tasks.general_regs(&init.owner);
        let entry = elf_entry(&elf);
        assert_eq!(regs.pc, entry, "entry point of the new image");
        let mut argc = [0u8; 8];
        env.mm
            .copy_in(init.address_space, regs.sp, &mut argc)
            .unwrap();
        assert_eq!(u64::from_le_bytes(argc), 2, "argc on the new stack");

        let tg = init.thread_group;
        let usr1 = env.tasks.sigaction(tg, SIGUSR1, None, &env.thread).unwrap();
        let usr2 = env.tasks.sigaction(tg, SIGUSR2, None, &env.thread).unwrap();
        assert_eq!(usr1.handler, SIG_DFL, "caught handler reset");
        assert_eq!(
            &env.tasks.comm(init.owner.handle())[..11],
            b"proc-model\0",
            "comm is the exec path's basename"
        );
        assert_eq!(usr2.handler, SIG_IGN, "ignored stays ignored");
        let tgid = env
            .tasks
            .task_meta(&env.thread, init.owner.handle())
            .unwrap()
            .tgid;
        let info = env.vfs.proc_processes().process_info(tgid).unwrap();
        assert_eq!(info.exe.as_deref(), Some("/proc-model"), "/proc/<pid>/exe");
        assert_eq!(info.cmdline, ["/proc-model", "x"], "/proc/<pid>/cmdline");
        assert!(files.get_fd_flags(keep_fd).is_ok());
        assert_eq!(files.get_fd_flags(cloexec_fd), Err(Errno::EBADF));
        drop(files);
        env.teardown(init);
    }
}

#[test]
fn execve_preserves_shared_files_and_image_at_external_pin_limit() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let elf = proc_model_fixture(arch);
        env.put_file(&init, b"/proc-model", &elf);
        let fd = env.open(&init, b"/proc-model", OpenFlags::CLOEXEC) as u32;
        let child_pid = ret(env.clone(&mut init, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let mut child = env.take_spawned();
        let old_as = child.address_space;
        let old_pc = env.tasks.general_regs(&child.owner).pc;
        let action = KernelSigAction {
            handler: 0x40_1000,
            ..Default::default()
        };
        env.tasks
            .sigaction(child.thread_group, SIGUSR1, Some(action), &env.thread)
            .unwrap();
        let path = env.mmap(old_as, PAGE, MAP_PRIVATE);
        env.write(old_as, path, b"/proc-model\0");
        let args = [path, 0, 0, 0, 0, 0];

        let shared = init.files.as_ref().unwrap();
        let before = shared.list_open_fds();
        let pinned = shared
            .get_and_pin(&env.thread, env.vfs.file_table(), fd)
            .unwrap();
        env.vfs.file_table().set_external_pins_for_test(
            &env.thread.pin(),
            pinned.handle(),
            (1 << 31) - 1,
        );
        let result = env.sys(&mut child, "execve", args);
        env.vfs
            .file_table()
            .set_external_pins_for_test(&env.thread.pin(), pinned.handle(), 2);
        env.vfs.unpin_file(&env.thread, pinned);

        assert_eq!(result, SyscallOutcome::Error(Errno::EMFILE));
        assert_eq!(child.address_space, old_as);
        assert_eq!(
            env.tasks
                .task_handles(&env.thread, child.owner.handle())
                .unwrap()
                .address_space,
            old_as
        );
        assert_eq!(env.tasks.general_regs(&child.owner).pc, old_pc);
        assert_eq!(
            env.tasks
                .sigaction(child.thread_group, SIGUSR1, None, &env.thread),
            Ok(action)
        );
        assert_eq!(shared.list_open_fds(), before);

        assert_eq!(
            env.sys(&mut child, "execve", args),
            SyscallOutcome::NoWriteReturn
        );
        assert_eq!(env.tasks.general_regs(&child.owner).pc, elf_entry(&elf));
        assert_eq!(
            env.vfs
                .proc_files(child_pid as u32)
                .unwrap()
                .get_fd_flags(fd),
            Err(Errno::EBADF)
        );
        assert_eq!(shared.get_fd_flags(fd), Ok(rvisor_kernel_fs::FD_CLOEXEC));
        env.exit(child, TaskExit::GroupExited(0));
        env.teardown(init);
    }
}

fn execve_with_sibling(
    env: &mut Env,
    task: &mut NewTask,
    before_sibling_exit: impl FnOnce() -> Result<(), Errno> + Send,
) -> SyscallOutcome {
    let page = env.mmap(task.address_space, PAGE, MAP_PRIVATE);
    env.write(task.address_space, page, b"/prog\0");
    let flags = CLONE_FILES | CLONE_THREAD | CLONE_VM | CLONE_SIGHAND;
    ret(env.clone(task, flags, page + 0x800, 0, 0, 0));
    let sibling = env.take_spawned();
    exec_with_existing_sibling(env, task, page, sibling, before_sibling_exit)
}

fn exec_with_existing_sibling(
    env: &mut Env,
    task: &mut NewTask,
    page: u64,
    sibling: NewTask,
    before_sibling_exit: impl FnOnce() -> Result<(), Errno> + Send,
) -> SyscallOutcome {
    let kernel = Arc::clone(env.kernel());
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let tasks = kernel.tasks();
            let thread = tasks.quiescence().register();
            let until = Instant::now() + Duration::from_secs(20);
            let zapped = loop {
                if tasks
                    .pending_signals(&sibling.owner, &thread)
                    .contains(SIGKILL)
                {
                    break true;
                }
                if Instant::now() >= until {
                    break false;
                }
                std::thread::yield_now();
            };
            let result = before_sibling_exit();
            kernel.finish_task(
                sibling.owner,
                sibling.thread_group,
                TaskExit::Exited(0),
                sibling.files,
                sibling.fs_ctx,
                &thread,
            );
            assert!(zapped, "exec did not queue the sibling's SIGKILL");
            result.unwrap();
        });
        env.sys(task, "execve", [page, 0, 0, 0, 0, 0])
    })
}

#[test]
fn execve_observes_cloexec_set_before_sibling_exit() {
    for arch in ARCHES {
        let (mut env, mut parent) = Env::new(arch);
        env.put_file(&parent, b"/prog", &proc_model_fixture(arch));
        let fd = env.open(&parent, b"/prog", OpenFlags::RDONLY) as u32;
        let pid = ret(env.clone(&mut parent, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let mut child = env.take_spawned();
        let shared = parent.files.as_ref().unwrap();
        assert_eq!(
            execve_with_sibling(&mut env, &mut child, || shared
                .set_fd_flags(fd, rvisor_kernel_fs::FD_CLOEXEC)),
            SyscallOutcome::NoWriteReturn
        );
        assert_eq!(shared.get_fd_flags(fd), Ok(rvisor_kernel_fs::FD_CLOEXEC));
        assert_eq!(
            env.vfs.proc_files(pid as u32).unwrap().get_fd_flags(fd),
            Err(Errno::EBADF)
        );
        env.exit(child, TaskExit::Exited(0));
        env.teardown(parent);
    }
}

#[test]
fn execve_keeps_posix_lock_owner_after_last_sharing_sibling_exits() {
    use rvisor_kernel_fs::lock::{F_GETLK, F_RDLCK, F_SETLK, F_UNLCK, F_WRLCK, Flock};

    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        env.put_file(&init, b"/prog", &proc_model_fixture(arch));
        let fd = env.open(&init, b"/prog", OpenFlags::RDONLY) as u32;
        ret(env.clone(&mut init, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        env.exit(env.take_spawned(), TaskExit::Exited(0));

        let pid = env.tid(&init);
        let files = init.files.as_ref().unwrap();
        env.vfs.register_proc_files(pid, files);
        let mut lock = Flock {
            l_type: F_RDLCK,
            l_len: 10,
            ..Default::default()
        };
        env.vfs
            .fcntl_lock(
                files,
                fd,
                F_SETLK,
                &mut lock,
                pid as i32,
                &init.owner,
                &mut env.thread,
            )
            .unwrap();
        assert_eq!(
            execve_with_sibling(&mut env, &mut init, || Ok(())),
            SyscallOutcome::NoWriteReturn
        );
        lock.l_type = F_WRLCK;
        env.vfs
            .fcntl_lock(
                &env.vfs.proc_files(pid).unwrap(),
                fd,
                F_GETLK,
                &mut lock,
                pid as i32,
                &init.owner,
                &mut env.thread,
            )
            .unwrap();
        assert_eq!(lock.l_type, F_UNLCK);
        env.teardown(init);
    }
}

#[test]
fn execve_pin_refusal_after_sibling_exit_terminates_group() {
    for arch in ARCHES {
        let (mut env, mut parent) = Env::new(arch);
        env.put_file(&parent, b"/prog", &proc_model_fixture(arch));
        let fd = env.open(&parent, b"/prog", OpenFlags::CLOEXEC) as u32;
        let pid = ret(env.clone(&mut parent, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let mut child = env.take_spawned();
        let old_as = child.address_space;
        let spaces = env.mm.as_table().stats().live_rows;
        let shared = parent.files.as_ref().unwrap();
        let before = shared.list_open_fds();
        let pinned = shared
            .get_and_pin(&env.thread, env.vfs.file_table(), fd)
            .unwrap();
        env.vfs.file_table().set_external_pins_for_test(
            &env.thread.pin(),
            pinned.handle(),
            (1 << 31) - 1,
        );
        let result = execve_with_sibling(&mut env, &mut child, || Ok(()));
        env.vfs
            .file_table()
            .set_external_pins_for_test(&env.thread.pin(), pinned.handle(), 2);
        env.vfs.unpin_file(&env.thread, pinned);

        assert_eq!(result, SyscallOutcome::Error(Errno::EMFILE));
        assert!(env.tasks.is_group_exiting(child.thread_group));
        assert_eq!(child.address_space, old_as);
        assert_eq!(
            env.tasks
                .task_handles(&env.thread, child.owner.handle())
                .unwrap()
                .address_space,
            old_as
        );
        assert_eq!(env.mm.as_table().stats().live_rows, spaces);
        assert_eq!(shared.list_open_fds(), before);
        assert_eq!(shared.get_fd_flags(fd), Ok(rvisor_kernel_fs::FD_CLOEXEC));

        env.exit(child, TaskExit::Exited(0));
        let status = env.mmap(parent.address_space, PAGE, MAP_PRIVATE);
        assert_eq!(
            ret(env.sys(&mut parent, "wait4", [pid, status, 0, 0, 0, 0])),
            pid
        );
        assert_eq!(
            env.read_u32(parent.address_space, status),
            rvisor_kernel_abi::signal::SIGSEGV as u32
        );
        env.teardown(parent);
    }
}

#[test]
fn execve_pin_refusal_keeps_a_process_whose_other_thread_left_before_the_exec() {
    for arch in ARCHES {
        let (mut env, mut parent) = Env::new(arch);
        env.put_file(&parent, b"/prog", &proc_model_fixture(arch));
        let fd = env.open(&parent, b"/prog", OpenFlags::CLOEXEC) as u32;
        ret(env.clone(&mut parent, CLONE_FILES | SIGCHLD as u64, 0, 0, 0, 0));
        let mut child = env.take_spawned();
        let page = env.mmap(child.address_space, PAGE, MAP_PRIVATE);
        env.write(child.address_space, page, b"/prog\0");
        let flags = CLONE_FILES | CLONE_THREAD | CLONE_VM | CLONE_SIGHAND;
        ret(env.clone(&mut child, flags, page + 0x800, 0, 0, 0));
        env.exit(env.take_spawned(), TaskExit::Exited(0));

        let shared = parent.files.as_ref().unwrap();
        let pinned = shared
            .get_and_pin(&env.thread, env.vfs.file_table(), fd)
            .unwrap();
        env.vfs.file_table().set_external_pins_for_test(
            &env.thread.pin(),
            pinned.handle(),
            (1 << 31) - 1,
        );
        let result = env.sys(&mut child, "execve", [page, 0, 0, 0, 0, 0]);
        env.vfs
            .file_table()
            .set_external_pins_for_test(&env.thread.pin(), pinned.handle(), 2);
        env.vfs.unpin_file(&env.thread, pinned);

        assert_eq!(result, SyscallOutcome::Error(Errno::EMFILE));
        assert!(!env.tasks.is_group_exiting(child.thread_group));
        env.exit(child, TaskExit::GroupExited(0));
        env.teardown(parent);
    }
}

/// A forked child, a thread and an exec'd image all map the one `vvar` page and the
/// vDSO image, and `execve` announces the vDSO in the new image's auxv.
#[test]
fn fork_clone_and_execve_keep_the_vdso_pages_and_at_sysinfo_ehdr() {
    const AT_NULL: u64 = 0;
    const AT_SYSINFO_EHDR: u64 = 33;
    for arch in ARCHES {
        let layout = NullPlatform::new(arch).layout();
        let vvar_va = vvar_page_for_layout(&layout).unwrap();
        let vdso_va = vdso_page_for_layout(&layout).unwrap();
        let image = b"\x7fELF stand-in vDSO image".to_vec();
        let (mut env, mut init) = Env::with_mm_config(
            arch,
            MmConfig {
                vdso: Some(VdsoConfig {
                    vvar_va,
                    vdso_va,
                    image: image.clone(),
                }),
                ..MmConfig::default()
            },
        );
        assert_eq!(GuestMm::vdso_base(env.mm.as_ref()), Some(vdso_va));
        let vvar = env.mm.vvar_slice().unwrap();
        // What the warden's `vvar` writer publishes, as every address space sees it.
        let publish = |env: &Env, word: u32| {
            env.pool
                .copy_to_guest(vvar.extent, 0, &word.to_le_bytes())
                .unwrap()
        };
        let sees = |env: &Env, a: Handle<AddressSpace>, word: u32| {
            let mut got = vec![0u8; image.len()];
            env.mm.copy_in(a, vdso_va, &mut got).unwrap();
            assert_eq!(got, image, "{arch:?}: vDSO image");
            assert_eq!(env.read_u32(a, vvar_va), word, "{arch:?}: vvar page");
        };
        publish(&env, 1);
        sees(&env, init.address_space, 1);

        let flags = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
        let page = env.mmap(init.address_space, PAGE, MAP_PRIVATE);
        ret(env.clone(&mut init, flags, page + 0x800, 0, 0, 0));
        let thread = env.take_spawned();
        assert_eq!(thread.address_space, init.address_space);

        ret(env.clone(&mut init, SIGCHLD as u64, 0, 0, 0, 0));
        let mut child = env.take_spawned();
        assert_ne!(child.address_space, init.address_space);
        sees(&env, child.address_space, 1);

        // The forked child execs: a third address space.
        let elf = proc_model_fixture(arch);
        env.put_file(&child, b"/proc-model", &elf);
        let (path, argv) = (page + 0x100, page + 0x400);
        env.write(child.address_space, path, b"/proc-model\0");
        env.write(child.address_space, argv, &path.to_le_bytes());
        env.write(child.address_space, argv + 8, &0u64.to_le_bytes());
        assert_eq!(
            env.sys(&mut child, "execve", [path, argv, argv + 8, 0, 0, 0]),
            SyscallOutcome::NoWriteReturn
        );
        let read_u64 = |env: &Env, addr: u64| {
            let mut b = [0u8; 8];
            env.mm.copy_in(child.address_space, addr, &mut b).unwrap();
            u64::from_le_bytes(b)
        };
        // Stack at entry: argc, argv[0], NULL, envp NULL, then auxv pairs.
        let sp = env.tasks.general_regs(&child.owner).sp;
        assert_eq!(read_u64(&env, sp), 1, "argc");
        let mut at = sp + 8 * 4;
        let mut sysinfo_ehdr = None;
        loop {
            let (key, value) = (read_u64(&env, at), read_u64(&env, at + 8));
            if key == AT_NULL {
                break;
            }
            if key == AT_SYSINFO_EHDR {
                sysinfo_ehdr = Some(value);
            }
            at += 16;
        }
        assert_eq!(sysinfo_ehdr, Some(vdso_va), "{arch:?}: AT_SYSINFO_EHDR");

        // One page behind all three address spaces: a later publish reaches each.
        publish(&env, 2);
        sees(&env, init.address_space, 2);
        sees(&env, child.address_space, 2);

        env.exit(thread, TaskExit::Exited(0));
        env.exit(child, TaskExit::Exited(0));
        env.teardown(init);
    }
}

#[test]
fn execve_propagates_guest_cpu_hwcap_into_auxv() {
    const AT_HWCAP: u64 = 16;
    const AT_HWCAP2: u64 = 26;

    #[cfg(not(target_arch = "x86_64"))]
    let (guest_cpu, expected_hwcap, expected_hwcap2) = {
        use rvisor_kernel_arch::arm64::{CpuFeatures, hwcap, hwcap2};
        // Include both allowed and hidden bits to verify hidden bits are stripped
        // even if a caller passes an unmasked host descriptor.
        let raw = CpuFeatures {
            hwcap: hwcap::FP
                | hwcap::ASIMD
                | hwcap::CRC32
                | hwcap::ATOMICS
                | hwcap::SHA2
                | hwcap::SVE
                | hwcap::PACA
                | hwcap::PACG
                | hwcap::CPUID,
            hwcap2: hwcap2::DCPODP
                | hwcap2::FRINT
                | hwcap2::I8MM
                | hwcap2::BF16
                | hwcap2::SVE2
                | hwcap2::BTI
                | hwcap2::MTE,
            ..CpuFeatures::default()
        };
        let view = raw.guest_view();
        (raw, view.hwcap, view.hwcap2)
    };

    #[cfg(target_arch = "x86_64")]
    let (guest_cpu, expected_hwcap, expected_hwcap2) =
        (rvisor_kernel_arch::CpuFeatures::default(), 0u64, 0u64);

    for arch in ARCHES {
        let (mut env, mut init) = Env::with_guest_cpu(arch, guest_cpu);
        let elf = proc_model_fixture(arch);
        let (thread, fs) = (&env.thread, init.fs_ctx.unwrap());
        env.vfs.mkdir(thread, fs, b"/bin", 0o755).unwrap();
        env.put_file(&init, b"/bin/prog", &elf);

        let res = env.execveat(&mut init, AT_FDCWD, b"/bin/prog", &[b"/bin/prog"], 0);
        assert_eq!(res, SyscallOutcome::NoWriteReturn);
        assert_eq!(env.aux(&init, AT_HWCAP), Some(expected_hwcap));
        assert_eq!(env.aux(&init, AT_HWCAP2), Some(expected_hwcap2));

        env.teardown(init);
    }
}

const AT_FDCWD: u64 = -100i64 as u64;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_EMPTY_PATH: u64 = 0x1000;

fn strs(v: &[&[u8]]) -> Vec<Vec<u8>> {
    v.iter().map(|s| s.to_vec()).collect()
}

/// gVisor `ExecveatTest.*`, Linux `do_execveat_common` / `do_open_execat`.
#[test]
fn execveat_resolves_dirfd_empty_path_and_nofollow() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let elf = proc_model_fixture(arch);
        let (thread, fs) = (&env.thread, init.fs_ctx.unwrap());
        env.vfs.mkdir(thread, fs, b"/bin", 0o755).unwrap();
        env.vfs.mkdir(thread, fs, b"/real", 0o755).unwrap();
        env.put_file(&init, b"/bin/prog", &elf);
        env.put_file(&init, b"/real/prog", &elf);
        env.put_mode(&init, b"/bin/data", &elf, 0o644);
        env.vfs
            .symlink(thread, fs, b"/bin/prog", b"/bin/link")
            .unwrap();
        env.vfs.symlink(thread, fs, b"/real", b"/dirlink").unwrap();
        env.vfs
            .mknod(thread, fs, b"/bin/fifo", 0o1_0755, 0)
            .unwrap();
        env.vfs.mkdir(thread, fs, b"/noexec", 0o755).unwrap();
        let noexec = MemFs::new(
            Arc::clone(&env._quiescence),
            thread,
            Arc::clone(env.vfs.mem_store()),
        )
        .unwrap();
        env.vfs
            .mount_at(
                thread,
                fs,
                b"/noexec",
                noexec.filesystem(),
                MountFlags::NOEXEC,
            )
            .unwrap();
        env.put_file(&init, b"/noexec/prog", &elf);

        let dir = env.open(&init, b"/bin", OpenFlags::DIRECTORY);
        let file = env.open(&init, b"/bin/prog", OpenFlags::RDONLY);
        let opath = env.open(&init, b"/bin/prog", OpenFlags::PATH);
        let via_link = env.open(&init, b"/bin/link", OpenFlags::RDONLY);
        let cloexec = env.open(&init, b"/bin/prog", OpenFlags::CLOEXEC);
        let fifo = env.open(
            &init,
            b"/bin/fifo",
            OpenFlags(OpenFlags::RDWR.0 | OpenFlags::NONBLOCK.0),
        );
        let files = Arc::clone(init.files.as_ref().unwrap());
        env.vfs
            .write(&env.thread, &files, fifo as u32, b"queued")
            .unwrap();
        let old_as = init.address_space;

        for (dirfd, path, flags, want) in [
            (u64::MAX, &b""[..], 0xffff, Errno::EINVAL),
            (opath, b"", 0, Errno::ENOENT),
            (AT_FDCWD, b"", 0, Errno::ENOENT),
            (AT_FDCWD, b"", AT_EMPTY_PATH, Errno::EACCES),
            (dir, b"", AT_EMPTY_PATH, Errno::EACCES),
            (u64::MAX, b"", AT_EMPTY_PATH, Errno::EBADF),
            (99, b"prog", 0, Errno::EBADF),
            (file, b"prog", 0, Errno::ENOTDIR),
            (dir, b"missing", 0, Errno::ENOENT),
            (dir, b"link", AT_SYMLINK_NOFOLLOW, Errno::ELOOP),
            (AT_FDCWD, b"/bin/link", AT_SYMLINK_NOFOLLOW, Errno::ELOOP),
            (dir, b"data", 0, Errno::EACCES),
            (AT_FDCWD, b"/bin", 0, Errno::EACCES),
            (AT_FDCWD, b"/bin/fifo", 0, Errno::EACCES),
            (AT_FDCWD, b"/noexec/prog", 0, Errno::EACCES),
            (AT_FDCWD, b"/bin/prog/", 0, Errno::ENOTDIR),
        ] {
            assert_eq!(
                env.execveat(&mut init, dirfd, path, &[b"a0"], flags),
                SyscallOutcome::Error(want),
                "{arch:?} dirfd={} path={:?} flags={flags:#x}",
                dirfd as i64,
                String::from_utf8_lossy(path)
            );
            assert_eq!(init.address_space, old_as, "a failed exec keeps the image");
        }

        let fd_path = |fd: u64, rest: &str| format!("/dev/fd/{fd}{rest}").into_bytes();
        for (dirfd, path, flags, execfn, comm) in [
            (
                cloexec,
                &b""[..],
                AT_EMPTY_PATH,
                fd_path(cloexec, ""),
                &b"prog"[..],
            ),
            (AT_FDCWD, b"/bin/prog", 0, b"/bin/prog".to_vec(), b"prog"),
            (dir, b"prog", 0, fd_path(dir, "/prog"), b"prog"),
            (dir, b"prog", AT_EMPTY_PATH, fd_path(dir, "/prog"), b"prog"),
            (
                u64::MAX,
                b"/bin/prog",
                AT_EMPTY_PATH,
                b"/bin/prog".to_vec(),
                b"prog",
            ),
            (opath, b"", AT_EMPTY_PATH, fd_path(opath, ""), b"prog"),
            (
                via_link,
                b"",
                AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW,
                fd_path(via_link, ""),
                b"prog",
            ),
            (dir, b"link", 0, fd_path(dir, "/link"), b"link"),
            (
                AT_FDCWD,
                b"/dirlink/prog",
                AT_SYMLINK_NOFOLLOW,
                b"/dirlink/prog".to_vec(),
                b"prog",
            ),
        ] {
            let before = init.address_space;
            assert_eq!(
                env.execveat(&mut init, dirfd, path, &[b"a0", b"a1"], flags),
                SyscallOutcome::NoWriteReturn,
                "{arch:?} dirfd={} path={:?} flags={flags:#x}",
                dirfd as i64,
                String::from_utf8_lossy(path)
            );
            assert_eq!(env.mm.refcount(before), None, "old image released");
            let (argv, got_execfn) = env.exec_image(&init);
            assert_eq!(argv, strs(&[b"a0", b"a1"]));
            assert_eq!(got_execfn, execfn);
            assert_eq!(env.comm(&init), comm);
        }
        let mut queued = [0u8; 8];
        let n = env
            .vfs
            .read(&env.thread, &files, fifo as u32, &mut queued)
            .unwrap();
        assert_eq!(&queued[..n], b"queued", "exec of a FIFO never opens it");
        assert_eq!(files.get_fd_flags(cloexec as u32), Err(Errno::EBADF));
        assert!(files.get_fd_flags(opath as u32).is_ok());
        drop(files);
        env.teardown(init);
    }
}

/// `(dirfd, path, flags, argv, argv the interpreter gets, comm)`.
type ScriptCase<'a> = (u64, &'a [u8], u64, &'a [&'a [u8]], Vec<&'a [u8]>, &'a [u8]);

/// gVisor `ExecTest.InterpreterScript*`, Linux `fs/binfmt_script.c`.
#[test]
fn interpreter_scripts_rewrite_argv_like_binfmt_script() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let elf = proc_model_fixture(arch);
        let (thread, fs) = (&env.thread, init.fs_ctx.unwrap());
        env.vfs.mkdir(thread, fs, b"/bin", 0o755).unwrap();
        env.put_file(&init, b"/bin/prog", &elf);
        env.vfs
            .symlink(thread, fs, b"/bin/prog", b"/interp")
            .unwrap();
        for (path, text) in [
            (&b"/plain"[..], &b"#!/interp"[..]),
            (b"/arg", b"#!/interp foo bar\n"),
            (b"/blanks", b"#! \t/interp  \t\necho\n"),
            (b"/two-blanks", b"#!/interp  foo"),
            (b"/nul", b"#!/interp foo\0bar"),
            (b"/trailing-blank", b"#!/interp "),
            (b"/s1", b"#!/arg a1\n"),
            (b"/s2", b"#!/s1 a2\n"),
            (b"/s3", b"#!/s2\n"),
            (b"/s4", b"#!/s3\n"),
            (b"/s5", b"#!/s4\n"),
            (b"/no-path", b"#!\n\n"),
            (b"/only-blanks", b"#!   \n"),
            (b"/empty", b""),
            (b"/text", b"echo hi\n"),
            (b"/missing-interp", b"#!/nowhere/sh\n"),
            (b"/dir-interp", b"#!/bin\n"),
            (b"/noexec-interp", b"#!/data\n"),
            (b"/bang", b"#!"),
        ] {
            env.put_file(&init, path, text);
        }
        env.put_mode(&init, b"/data", &elf, 0o644);
        env.put_mode(&init, b"/noexec-script", b"#!/interp\n", 0o644);
        let long = [&b"#!/"[..], &[b'p'; 300], b"\n"].concat();
        env.put_file(&init, b"/long-path", &long);
        let long = [&b"#!/interp "[..], &[b'A'; 300], b"\n"].concat();
        env.put_file(&init, b"/long-arg", &long);
        let files = Arc::clone(init.files.as_ref().unwrap());
        let old_as = init.address_space;

        for (path, want) in [
            (&b"/no-path"[..], Errno::ENOEXEC),
            (b"/only-blanks", Errno::ENOEXEC),
            (b"/empty", Errno::ENOEXEC),
            (b"/text", Errno::ENOEXEC),
            (b"/long-path", Errno::ENOEXEC),
            (b"/missing-interp", Errno::ENOENT),
            (b"/dir-interp", Errno::EACCES),
            (b"/noexec-interp", Errno::EACCES),
            (b"/noexec-script", Errno::EACCES),
            (b"/bang", Errno::EACCES),
            (b"/s5", Errno::ELOOP),
        ] {
            assert_eq!(
                env.execveat(&mut init, AT_FDCWD, path, &[b"a0"], 0),
                SyscallOutcome::Error(want),
                "{arch:?} {}",
                String::from_utf8_lossy(path)
            );
            assert_eq!(init.address_space, old_as, "a failed exec keeps the image");
        }

        // A script reached through a close-on-exec descriptor could not be opened
        // by its interpreter (`/dev/fd/N` is gone by then): ENOENT.
        let root = env.open(&init, b"/", OpenFlags::DIRECTORY);
        let root_cloexec = env.open(
            &init,
            b"/",
            OpenFlags(OpenFlags::DIRECTORY.0 | OpenFlags::CLOEXEC.0),
        );
        let script = env.open(&init, b"/arg", OpenFlags::RDONLY);
        let script_cloexec = env.open(&init, b"/arg", OpenFlags::CLOEXEC);
        for (dirfd, path, flags) in [
            (script_cloexec, &b""[..], AT_EMPTY_PATH),
            (root_cloexec, b"arg", 0),
        ] {
            assert_eq!(
                env.execveat(&mut init, dirfd, path, &[b"a0"], flags),
                SyscallOutcome::Error(Errno::ENOENT)
            );
        }

        let fd_path = |fd: u64, rest: &str| format!("/dev/fd/{fd}{rest}").into_bytes();
        let script_fd = fd_path(script, "");
        let root_arg = fd_path(root, "/arg");
        let long_arg = [b'A'; 245];
        let cases: Vec<ScriptCase<'_>> = vec![
            (
                AT_FDCWD,
                b"/plain",
                0,
                &[b"REPLACED"],
                vec![b"/interp", b"/plain"],
                b"plain",
            ),
            (
                AT_FDCWD,
                b"/plain",
                0,
                &[],
                vec![b"/interp", b"/plain"],
                b"plain",
            ),
            (
                AT_FDCWD,
                b"plain",
                0,
                &[b"a0", b"x"],
                vec![b"/interp", b"plain", b"x"],
                b"plain",
            ),
            (
                AT_FDCWD,
                b"/arg",
                0,
                &[b"a0", b"x", b"y"],
                vec![b"/interp", b"foo bar", b"/arg", b"x", b"y"],
                b"arg",
            ),
            (
                AT_FDCWD,
                b"/blanks",
                0,
                &[b"a0"],
                vec![b"/interp", b"/blanks"],
                b"blanks",
            ),
            (
                AT_FDCWD,
                b"/two-blanks",
                0,
                &[b"a0"],
                vec![b"/interp", b"foo", b"/two-blanks"],
                b"two-blanks",
            ),
            (
                AT_FDCWD,
                b"/nul",
                0,
                &[b"a0"],
                vec![b"/interp", b"foo", b"/nul"],
                b"nul",
            ),
            (
                AT_FDCWD,
                b"/trailing-blank",
                0,
                &[b"a0"],
                vec![b"/interp", b"", b"/trailing-blank"],
                b"trailing-blank",
            ),
            (
                AT_FDCWD,
                b"/long-arg",
                0,
                &[b"a0"],
                vec![b"/interp", &long_arg, b"/long-arg"],
                b"long-arg",
            ),
            (
                AT_FDCWD,
                b"/s2",
                0,
                &[b"a0", b"x"],
                vec![
                    b"/interp", b"foo bar", b"/arg", b"a1", b"/s1", b"a2", b"/s2", b"x",
                ],
                b"s2",
            ),
            (
                AT_FDCWD,
                b"/s4",
                0,
                &[b"a0"],
                vec![
                    b"/interp", b"foo bar", b"/arg", b"a1", b"/s1", b"a2", b"/s2", b"/s3", b"/s4",
                ],
                b"s4",
            ),
            (
                script,
                b"",
                AT_EMPTY_PATH,
                &[b"a0", b"x"],
                vec![b"/interp", b"foo bar", &script_fd, b"x"],
                b"prog",
            ),
            (
                root,
                b"arg",
                0,
                &[b"a0"],
                vec![b"/interp", b"foo bar", &root_arg],
                b"arg",
            ),
        ];
        for (dirfd, path, flags, argv, want_argv, comm) in cases {
            let before = init.address_space;
            let name = String::from_utf8_lossy(path).into_owned();
            assert_eq!(
                env.execveat(&mut init, dirfd, path, argv, flags),
                SyscallOutcome::NoWriteReturn,
                "{arch:?} {name}"
            );
            assert_eq!(env.mm.refcount(before), None, "old image released");
            let (got_argv, execfn) = env.exec_image(&init);
            assert_eq!(got_argv, strs(&want_argv), "{arch:?} {name}");
            assert_eq!(
                execfn,
                want_argv[want_argv.len() - argv.len().max(1)],
                "AT_EXECFN is the script as it was named to execve"
            );
            assert_eq!(
                env.comm(&init),
                comm,
                "comm: the script's name, or through its descriptor the final file's (Linux 6.14+)"
            );
            assert_eq!(
                env.tasks.general_regs(&init.owner).pc,
                elf_entry(&elf),
                "the interpreter's image runs"
            );
        }
        assert_eq!(files.get_fd_flags(script_cloexec as u32), Err(Errno::EBADF));
        drop(files);
        env.teardown(init);
    }
}

const DYN_VADDR: u64 = 0x2000_0000;

/// One page of `ET_EXEC` at [`DYN_VADDR`] whose `PT_INTERP` names `interp`.
fn dynamic_exe(arch: ArchKind, interp: &[u8]) -> Vec<u8> {
    let mut img = vec![0u8; PAGE as usize];
    let put = |img: &mut Vec<u8>, at: usize, v: &[u8]| img[at..at + v.len()].copy_from_slice(v);
    let machine: u16 = if arch == ArchKind::Arm64 { 183 } else { 62 };
    put(&mut img, 0, b"\x7fELF\x02\x01\x01");
    put(&mut img, 16, &2u16.to_le_bytes());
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

/// gVisor `exec_binary.cc` `InterpreterScriptTest.*` with an `ELFInterpreter`: a
/// script's interpreter may itself be dynamically linked; both images load.
#[test]
fn script_interpreter_may_be_dynamically_linked() {
    for arch in ARCHES {
        let (mut env, mut init) = Env::new(arch);
        let ld = proc_model_fixture(arch);
        env.put_file(&init, b"/ld.so", &ld);
        env.put_file(&init, b"/dyn", &dynamic_exe(arch, b"/ld.so"));
        env.put_file(&init, b"/script", b"#!/dyn -x\n");
        let before = init.address_space;
        assert_eq!(
            env.execveat(&mut init, AT_FDCWD, b"/script", &[b"a0", b"y"], 0),
            SyscallOutcome::NoWriteReturn,
            "{arch:?}"
        );
        assert_eq!(env.mm.refcount(before), None, "old image released");
        let (argv, execfn) = env.exec_image(&init);
        assert_eq!(argv, strs(&[b"/dyn", b"-x", b"/script", b"y"]));
        assert_eq!(execfn, b"/script");
        assert_eq!(env.aux(&init, 9), Some(DYN_VADDR + 0x200), "AT_ENTRY");
        assert_eq!(
            env.tasks.general_regs(&init.owner).pc,
            elf_entry(&ld),
            "the dynamic interpreter's own interpreter runs first"
        );
        env.teardown(init);
    }
}

fn elf_entry(elf: &[u8]) -> u64 {
    u64::from_le_bytes(elf[24..32].try_into().unwrap())
}

// ============================================================================
// Live: real musl guests, one host thread + vCPU per task
// ============================================================================

/// Runs each task on its own `std::thread`, creating and destroying its vCPU there.
struct ThreadSpawner<P: Platform + 'static> {
    platform: Arc<P>,
    quiescence: Arc<QuiescenceDomain>,
    live: Arc<(Mutex<usize>, Condvar)>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl<P: Platform + 'static> ThreadSpawner<P> {
    fn new(platform: Arc<P>, quiescence: Arc<QuiescenceDomain>) -> Arc<Self> {
        Arc::new(Self {
            platform,
            quiescence,
            live: Arc::new((Mutex::new(0), Condvar::new())),
            handles: Mutex::new(Vec::new()),
        })
    }

    fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.live;
        let mut live = lock.lock().unwrap();
        while *live != 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            live = cv.wait_timeout(live, deadline - now).unwrap().0;
        }
        drop(live);
        for h in std::mem::take(&mut *self.handles.lock().unwrap()) {
            h.join().expect("task thread panicked");
        }
        true
    }
}

impl<P: Platform + 'static> TaskSpawner for ThreadSpawner<P> {
    fn spawn(&self, kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
        static NEXT_VCPU: AtomicU32 = AtomicU32::new(1);
        *self.live.0.lock().unwrap() += 1;
        let platform = Arc::clone(&self.platform);
        let quiescence = Arc::clone(&self.quiescence);
        let live = Arc::clone(&self.live);
        let id = VcpuId(1_000 + NEXT_VCPU.fetch_add(1, Ordering::Relaxed));
        let h = std::thread::Builder::new()
            .name("m2-task".into())
            .spawn(move || {
                let mut thread = quiescence.register();
                match platform.new_vcpu(&VcpuConfig {
                    id,
                    cpu_features: Default::default(),
                }) {
                    Ok(vcpu) => {
                        let _ = run_guest_task(&kernel, task, vcpu, &mut thread);
                        let _ = platform.destroy_vcpu(vcpu);
                    }
                    Err(_) => kernel.discard_task(task, &thread),
                }
                drop(kernel);
                drop(thread);
                *live.0.lock().unwrap() -= 1;
                live.1.notify_all();
            })
            .expect("spawn task thread");
        self.handles.lock().unwrap().push(h);
        Ok(())
    }

    fn spawn_service(&self, name: &'static str, f: Box<dyn FnOnce() + Send>) -> bool {
        std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .is_ok()
    }
}

/// A live sandbox: VFS with `/bin/proc-model`, init task running on a real platform.
struct Live<P: Platform + 'static> {
    pool: Arc<ExtentPool>,
    tasks: Arc<TaskTables>,
    quiescence: Arc<QuiescenceDomain>,
    kernel: Option<Arc<Kernel>>,
    spawner: Arc<ThreadSpawner<P>>,
    init_tg: Handle<rvisor_kernel_core::kind::ThreadGroup>,
    _root: MemFs,
}

impl<P: Platform + 'static> Live<P> {
    fn boot(platform: Arc<P>, mode: &str) -> Self {
        Self::boot_fixture(platform, "proc-model", mode)
    }

    /// Boot `/bin/<name>` with `argv[1] = mode`.
    fn boot_fixture(platform: Arc<P>, name: &'static str, mode: &str) -> Self {
        let arch = platform.caps().arch;
        let path = format!("/bin/{name}");
        let quiescence = QuiescenceDomain::new();
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let mm = Arc::new(
            MmManager::new(
                tasks.table_set(),
                Arc::clone(&pool),
                Arc::clone(&platform),
                MmConfig::default(),
            )
            .unwrap(),
        );
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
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
        let files = FdTable::with_default_limit();
        vfs.mkdir(&thread, fs_ctx, b"/bin", 0o755).unwrap();
        let elf = fixture(arch, name);
        {
            let fd = vfs
                .open(
                    &thread,
                    fs_ctx,
                    &files,
                    path.as_bytes(),
                    OpenFlags(OpenFlags::WRONLY.0 | OpenFlags::CREAT.0),
                    0o755,
                )
                .unwrap();
            assert_eq!(vfs.write(&thread, &files, fd, &elf).unwrap(), elf.len());
            vfs.close(&thread, &files, fd).unwrap();
        }

        let spawner = ThreadSpawner::new(Arc::clone(&platform), Arc::clone(&quiescence));
        let kernel = Kernel::new(KernelConfig {
            platform: Arc::clone(&platform) as Arc<dyn Platform>,
            mm: Arc::clone(&mm) as Arc<dyn GuestMm>,
            tasks: Arc::clone(&tasks),
            vfs: Some(Arc::clone(&vfs)),
            net: None,
            spawner: Arc::clone(&spawner) as Arc<dyn TaskSpawner>,
            guest_cpu: rvisor_kernel_arch::CpuFeatures::default(),
        });

        let as_handle = mm.create_address_space(&thread).unwrap();
        let SpawnedTask {
            mut owner,
            thread_group,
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
        let argv: [&[u8]; 2] = [path.as_bytes(), mode.as_bytes()];
        let mut spec = rvisor_kernel_sys::ElfLoadSpec::new(&argv, &[b"HOME=/"]);
        spec.execfn = Some(path.as_bytes());
        let loaded =
            rvisor_kernel_sys::load_static_elf64(&mm, &thread, as_handle, &elf, &spec).unwrap();
        loaded.install_into_task(&tasks, &mut owner);
        drop(thread);

        kernel
            .spawn(NewTask {
                owner,
                thread_group,
                address_space: as_handle,
                files: Some(files),
                fs_ctx: Some(fs_ctx),
            })
            .unwrap_or_else(|_| panic!("spawn init"));
        Self {
            pool,
            tasks,
            quiescence,
            kernel: Some(kernel),
            spawner,
            init_tg: thread_group,
            _root: root,
        }
    }

    fn kernel(&self) -> &Arc<Kernel> {
        self.kernel.as_ref().unwrap()
    }

    /// Wait for every task, reap init, and return init's exit after checking frames.
    fn finish(mut self, timeout: Duration) -> TaskExit {
        if !self.spawner.wait_idle(timeout) {
            let thread = self.quiescence.register();
            self.kernel().kill_all(&thread);
            drop(thread);
            assert!(
                self.spawner.wait_idle(Duration::from_secs(20)),
                "tasks did not die"
            );
            panic!("guest did not finish within {timeout:?}");
        }
        let exit = self.kernel().init_exit().expect("init exited");
        assert!(self.kernel().vcpus().is_empty());
        let thread = self.quiescence.register();
        let mut deferred = DeferredList::new();
        let _ = self
            .tasks
            .reap_thread_group(self.init_tg, &thread, &mut deferred);
        self.tasks
            .drain_deferred_list(&mut deferred, &thread, |_| {});
        drop(thread);
        self.kernel = None;
        let pool = Arc::clone(&self.pool);
        drop(self);
        assert_eq!(pool.live_frames(), 0, "frames leaked after teardown");
        exit
    }
}

fn run_mode<P: Platform + 'static>(platform: Arc<P>, mode: &str) -> (TaskExit, String) {
    run_fixture(platform, "proc-model", mode)
}

fn run_fixture<P: Platform + 'static>(
    platform: Arc<P>,
    name: &'static str,
    mode: &str,
) -> (TaskExit, String) {
    let console = Console::capture();
    let live = Live::boot_fixture(platform, name, mode);
    let exit = live.finish(Duration::from_secs(60));
    (exit, console.text())
}

/// Runs every `proc-model` mode, including `exit-group` (which exits while a
/// sibling thread spins in guest code). Both x86-64 (#323) and arm64 (#322)
/// systrap run one stub thread per vCPU, so `exit-group` runs on every backend.
fn check_modes<P: Platform + 'static>(make: impl Fn() -> Arc<P>) {
    for (mode, want_exit, want_out) in [
        ("fork", TaskExit::GroupExited(0), "fork ok\n"),
        ("vfork", TaskExit::GroupExited(0), "vfork ok\n"),
        ("threads", TaskExit::GroupExited(0), "threads ok\n"),
        ("exit-group", TaskExit::GroupExited(5), ""),
        (
            "exec",
            TaskExit::GroupExited(0),
            "target hello K=V\nexec ok\n",
        ),
        (
            "exec-threaded",
            TaskExit::GroupExited(42),
            "target hello K=V\n",
        ),
        ("exec-race", TaskExit::GroupExited(42), "target hello K=V\n"),
        (
            "exec-script",
            TaskExit::GroupExited(0),
            "target /dev/fd/0/script K=V\nexec-script ok\n",
        ),
    ] {
        let (exit, out) = run_mode(make(), mode);
        assert_eq!((exit, out.as_str()), (want_exit, want_out), "mode {mode}");
    }
}

/// Interval timers (`fixtures/itimer.rs`): `ITIMER_REAL` interrupts a blocked
/// syscall (or restarts it under `SA_RESTART`) and reaches a guest spinning in
/// user mode, re-arms with its interval, CPU-time timers count only running
/// time, and timers survive `execve` but not `fork`.
fn check_itimers<P: Platform + 'static>(make: impl Fn() -> Arc<P>) {
    for mode in ["pause", "spin", "interval", "cpu", "restart", "exec"] {
        let (exit, out) = run_fixture(make(), "itimer", mode);
        assert_eq!(
            (exit, out.as_str()),
            (TaskExit::GroupExited(0), format!("{mode} ok\n").as_str()),
            "itimer {mode}"
        );
    }
}

/// A hot libc-shaped site in a private page (patched by x86-64 systrap) must not hide
/// kernel writes into that page after `fork` write-protected it, nor break `execve`.
#[cfg(target_arch = "x86_64")]
fn check_hot_site_modes<P: Platform + 'static>(make: impl Fn() -> Arc<P>) {
    for (mode, want_exit, want_out) in [
        ("rwx-fork", TaskExit::GroupExited(0), "rwx-fork ok\n"),
        ("exec-hot", TaskExit::GroupExited(42), "target hello K=V\n"),
    ] {
        let (exit, out) = run_mode(make(), mode);
        assert_eq!((exit, out.as_str()), (want_exit, want_out), "mode {mode}");
    }
}

/// Stop-the-world sees and parks every task of a multi-thread, multi-process guest.
fn check_stw_parks_every_task<P: Platform + 'static>(platform: Arc<P>) {
    let console = Console::capture();
    let live = Live::boot(platform, "spin");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !(console.text().contains("spinning") && live.kernel().vcpus().len() == 4) {
        assert!(
            Instant::now() < deadline,
            "guest never reached 4 running tasks"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let stw = StopTheWorldCoordinator::new();
    let registry = Arc::clone(live.kernel().vcpus());
    let guard = stw
        .stop_the_world(
            &live.tasks,
            &live.quiescence,
            Duration::from_secs(20),
            |t: Handle<Task>| registry.kick_task(t),
        )
        .expect("stop the world");
    let parked: HashSet<_> = guard.parked_tasks().iter().copied().collect();
    assert_eq!(parked.len(), 4, "every task parked");
    guard.resume();

    let thread = live.quiescence.register();
    live.kernel().kill_all(&thread);
    drop(thread);
    let exit = live.finish(Duration::from_secs(30));
    assert_eq!(
        exit,
        TaskExit::Signaled {
            signo: SIGKILL,
            core_dump: false
        }
    );
}

#[cfg(target_arch = "x86_64")]
mod live_x86_64 {
    use super::*;
    use rvisor_kernel_platform::{KvmPlatform, PtracePlatform, SeccompTrapPlatform};

    fn reg() -> Arc<BackingRegistry> {
        Arc::clone(&host_state().registry)
    }

    #[test]
    fn live_ptrace_process_model() {
        check_modes(|| Arc::new(PtracePlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_systrap_process_model() {
        check_modes(|| Arc::new(SeccompTrapPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_kvm_process_model() {
        match KvmPlatform::with_registry(reg()) {
            Ok(_) => {}
            Err(PlatformError::Unsupported) => {
                eprintln!("SKIPPED: KvmPlatform unsupported on this host");
                return;
            }
            Err(err) => panic!("KvmPlatform::with_registry failed unexpectedly: {err}"),
        }
        check_modes(|| Arc::new(KvmPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_systrap_hot_site_after_fork_and_exec() {
        check_hot_site_modes(|| Arc::new(SeccompTrapPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_ptrace_hot_site_after_fork_and_exec() {
        check_hot_site_modes(|| Arc::new(PtracePlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_systrap_stw_parks_every_task() {
        check_stw_parks_every_task(Arc::new(SeccompTrapPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_ptrace_itimers() {
        check_itimers(|| Arc::new(PtracePlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_systrap_itimers() {
        check_itimers(|| Arc::new(SeccompTrapPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_kvm_itimers() {
        if matches!(
            KvmPlatform::with_registry(reg()),
            Err(PlatformError::Unsupported)
        ) {
            eprintln!("SKIPPED: KvmPlatform unsupported on this host");
            return;
        }
        check_itimers(|| Arc::new(KvmPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_ptrace_stw_parks_every_task() {
        check_stw_parks_every_task(Arc::new(PtracePlatform::with_registry(reg()).unwrap()));
    }
}

#[cfg(target_arch = "aarch64")]
mod live_arm64 {
    use super::*;
    use rvisor_kernel_platform::{PtracePlatform, SeccompTrapPlatform};

    fn reg() -> Arc<BackingRegistry> {
        Arc::clone(&host_state().registry)
    }

    #[test]
    fn live_ptrace_process_model() {
        check_modes(|| Arc::new(PtracePlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_systrap_process_model() {
        check_modes(|| Arc::new(SeccompTrapPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_systrap_stw_parks_every_task() {
        check_stw_parks_every_task(Arc::new(SeccompTrapPlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_ptrace_itimers() {
        check_itimers(|| Arc::new(PtracePlatform::with_registry(reg()).unwrap()));
    }

    #[test]
    fn live_systrap_itimers() {
        check_itimers(|| Arc::new(SeccompTrapPlatform::with_registry(reg()).unwrap()));
    }
}
