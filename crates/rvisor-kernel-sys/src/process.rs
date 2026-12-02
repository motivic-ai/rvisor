//! M2 process model: sandbox-wide [`Kernel`] state, task spawning, `clone`,
//! `execve`, `vfork` completion, and task exit.
//!
//! Every guest task runs [`run_guest_task`] on its own host thread with its own
//! vCPU (the interim one-host-thread-per-guest-thread model). The host thread
//! itself is provided by a [`TaskSpawner`] (the warden, or a test harness), so
//! this crate never creates OS threads (Rule H1).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::{AT_EMPTY_PATH, AT_FDCWD, AT_SYMLINK_NOFOLLOW};
use rvisor_kernel_abi::signal::{SIGKILL, SIGSEGV, SigInfo, SigSet};
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_arch::arm64::Regs as Arm64Regs;
use rvisor_kernel_arch::x86_64::is_guest_user_addr;
use rvisor_kernel_core::kind::{AddressSpace, FileContent, FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{Platform, VcpuId};
use rvisor_kernel_fs::abi::{FD_CLOEXEC, is_reg, is_symlink};
use rvisor_kernel_fs::{
    FdTable, LookupFlags, MountFlags, OpenFlags, PathHandle, PinnedFile, PinnedPath,
    ProcProcessProvider, PtySignalEvent, PtySignalSink, Vfs,
};
use rvisor_kernel_mm::VmaOrigin;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{
    CAP_SYS_ADMIN, ExitStatus, ForkOptions, FutexKey, FutexMemError, GuestFutexMemory,
    RLIMIT_STACK, RobustListState, TaskTables, ThreadCloneOptions, WaitKind, WaitResult,
};

use crate::elf::{ElfImage, ElfLoadSpec, ElfMm, InterpResolver, LoadedElf, load_elf64};
use crate::itimer::ItimerTicker;
use crate::runloop::{RunLoopServices, sync_fp_from_platform};
use crate::script::{self, BINPRM_BUF_SIZE, Shebang};
use crate::sys::_fs::with_at;
use crate::{
    GuestMm, GuestMmProcView, RunLoopError, RunLoopHooks, RunLoopStats, SyscallArgs, SyscallCtx,
    SyscallOutcome, TaskExit, run_task_loop_with_services,
};

pub const CSIGNAL: u64 = 0x0000_00ff;
pub const CLONE_VM: u64 = 0x0000_0100;
pub const CLONE_FS: u64 = 0x0000_0200;
pub const CLONE_FILES: u64 = 0x0000_0400;
pub const CLONE_SIGHAND: u64 = 0x0000_0800;
pub const CLONE_PIDFD: u64 = 0x0000_1000;
pub const CLONE_PTRACE: u64 = 0x0000_2000;
pub const CLONE_VFORK: u64 = 0x0000_4000;
pub const CLONE_PARENT: u64 = 0x0000_8000;
pub const CLONE_THREAD: u64 = 0x0001_0000;
pub const CLONE_NEWNS: u64 = 0x0002_0000;
pub const CLONE_SYSVSEM: u64 = 0x0004_0000;
pub const CLONE_SETTLS: u64 = 0x0008_0000;
pub const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
pub const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
pub const CLONE_DETACHED: u64 = 0x0040_0000;
pub const CLONE_UNTRACED: u64 = 0x0080_0000;
pub const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000;
pub const CLONE_NEWUTS: u64 = 0x0400_0000;
pub const CLONE_NEWIPC: u64 = 0x0800_0000;
pub const CLONE_NEWUSER: u64 = 0x1000_0000;
pub const CLONE_NEWPID: u64 = 0x2000_0000;
pub const CLONE_NEWNET: u64 = 0x4000_0000;
pub const CLONE_IO: u64 = 0x8000_0000;
pub const CLONE_CLEAR_SIGHAND: u64 = 0x1_0000_0000;

const CLONE_NEW_PRIV_NS: u64 =
    CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWPID | CLONE_NEWNET | CLONE_NEWCGROUP;

const SUPPORTED_CLONE_FLAGS: u64 = CSIGNAL
    | CLONE_VM
    | CLONE_FS
    | CLONE_FILES
    | CLONE_SIGHAND
    | CLONE_PTRACE
    | CLONE_VFORK
    | CLONE_PARENT
    | CLONE_THREAD
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_DETACHED
    | CLONE_UNTRACED
    | CLONE_CHILD_SETTID
    | CLONE_IO
    | CLONE_CLEAR_SIGHAND;

/// A task created by `clone` (or the warden for init), handed to a [`TaskSpawner`].
pub struct NewTask {
    pub owner: PrivateOwner<Task>,
    pub thread_group: Handle<ThreadGroup>,
    pub address_space: Handle<AddressSpace>,
    pub files: Option<Arc<FdTable>>,
    pub fs_ctx: Option<Handle<FsContext>>,
}

/// Starts the host thread for a new guest task.
///
/// The thread must create the task's vCPU itself (some platforms pin a vCPU to
/// its creating thread), call [`run_guest_task`], then destroy the vCPU. On
/// failure the task is handed back so the caller can discard it.
pub trait TaskSpawner: Send + Sync {
    fn spawn(&self, kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask>;

    /// Start a host thread running kernel housekeeping `f` (the interval-timer
    /// ticker). `false` if this spawner provides none.
    fn spawn_service(&self, _name: &'static str, _f: Box<dyn FnOnce() + Send>) -> bool {
        false
    }
}

/// Task to vCPU map used to kick guests out of [`Platform::run`].
pub struct VcpuRegistry {
    platform: Arc<dyn Platform>,
    vcpus: Mutex<HashMap<Handle<Task>, VcpuId>>,
}

impl VcpuRegistry {
    pub fn new(platform: Arc<dyn Platform>) -> Arc<Self> {
        Arc::new(Self {
            platform,
            vcpus: Mutex::new(HashMap::new()),
        })
    }

    pub fn insert(&self, task: Handle<Task>, vcpu: VcpuId) {
        self.lock().insert(task, vcpu);
    }

    pub fn remove(&self, task: Handle<Task>) {
        self.lock().remove(&task);
    }

    pub fn vcpu_of(&self, task: Handle<Task>) -> Option<VcpuId> {
        self.lock().get(&task).copied()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn kick_task(&self, task: Handle<Task>) {
        if let Some(vcpu) = self.vcpu_of(task) {
            let _ = self.platform.kick(vcpu);
        }
    }

    pub fn kick_thread_group(&self, tasks: &TaskTables, tg: Handle<ThreadGroup>) {
        for t in tasks.thread_group_tasks(tg).unwrap_or_default() {
            self.kick_task(t);
        }
    }

    pub fn kick_all(&self) {
        let vcpus: Vec<VcpuId> = self.lock().values().copied().collect();
        for v in vcpus {
            let _ = self.platform.kick(v);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Handle<Task>, VcpuId>> {
        self.vcpus.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A terminal queued a signal: kick the vCPUs so tasks running guest code take it.
struct PtyKick(Weak<VcpuRegistry>);

impl PtySignalSink for PtyKick {
    fn on_signal(&self, _event: PtySignalEvent) {
        if let Some(vcpus) = self.0.upgrade() {
            vcpus.kick_all();
        }
    }
}

/// Construction parameters for [`Kernel`].
pub struct KernelConfig {
    pub platform: Arc<dyn Platform>,
    pub mm: Arc<dyn GuestMm>,
    pub tasks: Arc<TaskTables>,
    pub vfs: Option<Arc<Vfs>>,
    pub net: Option<Arc<NetSubsystem>>,
    pub spawner: Arc<dyn TaskSpawner>,
    /// Guest-visible CPU feature descriptor for this sandbox, propagated into
    /// `AT_HWCAP` / `AT_HWCAP2` on every `execve`.
    pub guest_cpu: rvisor_kernel_arch::CpuFeatures,
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
const fn guest_hwcap_pair(cpu: &rvisor_kernel_arch::CpuFeatures) -> (u64, u64) {
    let view = cpu.guest_view();
    (view.hwcap, view.hwcap2)
}

#[cfg(target_arch = "x86_64")]
#[inline]
const fn guest_hwcap_pair(_cpu: &rvisor_kernel_arch::CpuFeatures) -> (u64, u64) {
    (0, 0)
}

/// A command and the live processes forked from it, including reparented children.
struct SupervisedCommand {
    exit: Option<std::sync::mpsc::Sender<TaskExit>>,
    live: HashSet<Handle<ThreadGroup>>,
    cancelled: bool,
}

#[derive(Clone, Copy, Default)]
struct Ending {
    /// Exit of init's last thread.
    init_exit: Option<TaskExit>,
    /// `kill_all` has begun: a task that starts now never runs.
    killed: bool,
}

/// Sandbox-wide process state shared by every task of one sandbox.
pub struct Kernel {
    platform: Arc<dyn Platform>,
    mm: Arc<dyn GuestMm>,
    tasks: Arc<TaskTables>,
    vfs: Option<Arc<Vfs>>,
    net: Option<Arc<NetSubsystem>>,
    spawner: Arc<dyn TaskSpawner>,
    guest_cpu: rvisor_kernel_arch::CpuFeatures,
    vcpus: Arc<VcpuRegistry>,
    itimers: Arc<ItimerTicker>,
    /// Parent task -> `CLONE_VFORK` child it waits on.
    vforks: Mutex<HashMap<Handle<Task>, Handle<Task>>>,
    /// Live task -> weak reference to its initial [`FdTable`] (used by live VFS snapshot capture).
    task_fd_tables: Mutex<HashMap<Handle<Task>, Weak<FdTable>>>,
    /// Thread group -> the thread running `execve` in it. Every other thread of
    /// that group, including one cloned during the exec, is being killed.
    execing: Mutex<HashMap<Handle<ThreadGroup>, Handle<Task>>>,
    /// Task -> unshared `FdTable` installed by `execve` when `CLONE_FILES` was active.
    unshared_files: Mutex<HashMap<Handle<Task>, Arc<FdTable>>>,
    /// Tasks whose `FdTable` is shared with another process via `clone(CLONE_FILES)`
    /// (without `CLONE_THREAD`), requiring `unshare_files` on `execve`.
    shared_files_tasks: Mutex<HashSet<Handle<Task>>>,
    exec_count: AtomicUsize,
    /// One lock for both, taken by every task start and by `kill_all` before it scans: a
    /// start either unlocks first, and its task is in the scan, or finds the sandbox ending.
    ending: Mutex<Ending>,
    fatal_error: OnceLock<RunLoopError>,
    has_supervised: AtomicBool,
    supervised: Mutex<HashMap<Handle<ThreadGroup>, SupervisedCommand>>,
    stats: Mutex<RunLoopStats>,
    syscall_trace: OnceLock<SyscallTrace>,
}

/// Debugging observer of every completed guest syscall: `(tid, nr, args, outcome)`.
pub type SyscallTrace = Arc<dyn Fn(u32, u64, &SyscallArgs, SyscallOutcome) + Send + Sync>;

struct TraceHooks<'a> {
    trace: Option<&'a SyscallTrace>,
    tid: u32,
    args: SyscallArgs,
}

impl RunLoopHooks for TraceHooks<'_> {
    fn on_syscall_enter(&mut self, _nr: u64, args: &SyscallArgs, _regs: &Arm64Regs, _bypass: bool) {
        if self.trace.is_some() {
            self.args = *args;
        }
    }

    fn on_syscall_exit(&mut self, nr: u64, outcome: SyscallOutcome) {
        if let Some(trace) = self.trace {
            trace(self.tid, nr, &self.args, outcome);
        }
    }
}

impl Kernel {
    /// Also starts the kernel ticker through the spawner; without one, CPU time is
    /// read from the host clock and interval timers do not fire.
    pub fn new(cfg: KernelConfig) -> Arc<Self> {
        let vcpus = VcpuRegistry::new(Arc::clone(&cfg.platform));
        if let Some(vfs) = &cfg.vfs {
            let kick = Arc::new(PtyKick(Arc::downgrade(&vcpus)));
            vfs.pty_registry().set_signal_sink(Some(kick));
            vfs.set_proc_memory(Arc::new(GuestMmProcView(Arc::downgrade(&cfg.mm))));
        }
        let itimers = Arc::<ItimerTicker>::default();
        let (ticker, tasks, registry) = (
            Arc::clone(&itimers),
            Arc::clone(&cfg.tasks),
            Arc::clone(&vcpus),
        );
        cfg.tasks.enable_coarse_cpu_clock();
        if !cfg.spawner.spawn_service(
            "rvisor-ticker",
            Box::new(move || ticker.run(&tasks, &registry)),
        ) {
            cfg.tasks.disable_coarse_cpu_clock();
        }
        Arc::new(Self {
            platform: cfg.platform,
            mm: cfg.mm,
            tasks: cfg.tasks,
            vfs: cfg.vfs,
            net: cfg.net,
            spawner: cfg.spawner,
            guest_cpu: cfg.guest_cpu,
            vcpus,
            itimers,
            vforks: Mutex::new(HashMap::new()),
            task_fd_tables: Mutex::new(HashMap::new()),
            execing: Mutex::new(HashMap::new()),
            unshared_files: Mutex::new(HashMap::new()),
            shared_files_tasks: Mutex::new(HashSet::new()),
            exec_count: AtomicUsize::new(0),
            ending: Mutex::default(),
            fatal_error: OnceLock::new(),
            has_supervised: AtomicBool::new(false),
            supervised: Mutex::new(HashMap::new()),
            stats: Mutex::new(RunLoopStats::default()),
            syscall_trace: OnceLock::new(),
        })
    }

    /// Install a debugging observer of every completed syscall (first call wins).
    pub fn set_syscall_trace(&self, trace: SyscallTrace) {
        let _ = self.syscall_trace.set(trace);
    }

    pub fn platform(&self) -> &Arc<dyn Platform> {
        &self.platform
    }

    pub fn mm(&self) -> &Arc<dyn GuestMm> {
        &self.mm
    }

    pub fn tasks(&self) -> &Arc<TaskTables> {
        &self.tasks
    }

    pub fn vfs(&self) -> Option<&Arc<Vfs>> {
        self.vfs.as_ref()
    }

    pub fn vcpus(&self) -> &Arc<VcpuRegistry> {
        &self.vcpus
    }

    /// Active [`FdTable`] for a currently running task, if any.
    pub fn task_fd_table(&self, task: Handle<Task>) -> Option<Arc<FdTable>> {
        self.get_unshared_files(task).or_else(|| {
            self.task_fd_tables
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&task)
                .and_then(Weak::upgrade)
        })
    }

    /// `tg` armed an interval timer: have the ticker fire it.
    pub fn watch_itimers(&self, tg: Handle<ThreadGroup>) {
        if self.tasks.itimer_check_at(tg).is_some() {
            self.itimers.watch(tg);
        }
    }

    /// Sandbox-wide guest-visible CPU feature descriptor.
    pub fn guest_cpu(&self) -> rvisor_kernel_arch::CpuFeatures {
        self.guest_cpu
    }

    /// Guest-visible `(AT_HWCAP, AT_HWCAP2)` words derived from [`Self::guest_cpu`].
    pub fn guest_hwcap(&self) -> (u64, u64) {
        guest_hwcap_pair(&self.guest_cpu)
    }

    /// Exit of the init process's last thread, once it has exited.
    pub fn init_exit(&self) -> Option<TaskExit> {
        self.ending().init_exit
    }

    fn ending(&self) -> std::sync::MutexGuard<'_, Ending> {
        self.ending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The first run-loop error of any task before init's exit was recorded.
    pub fn fatal_error(&self) -> Option<RunLoopError> {
        self.fatal_error.get().copied()
    }

    fn fail_sandbox(&self, err: RunLoopError, thread: &RegisteredThread) {
        if self.init_exit().is_none() {
            let _ = self.fatal_error.set(err);
        }
        self.kill_all(thread);
    }

    /// Apply the guest stack limit to a newly loaded ELF program.
    pub fn apply_exec_stack_limit(&self, group: Handle<ThreadGroup>, spec: &mut ElfLoadSpec<'_>) {
        if let Ok(limit) = self.tasks.rlimit(group, RLIMIT_STACK) {
            spec.stack_size = limit.cur.clamp(64 * 1024, 128 * 1024 * 1024);
        }
    }

    /// A cancelled command can still have children handling their pending SIGKILL.
    pub fn has_supervised_commands(&self) -> bool {
        self.has_supervised.load(Ordering::Acquire)
    }

    /// Observe the final exit of a supervisor-launched thread group. Its parent
    /// can call wait4 concurrently, so capture the status at its point of publication.
    pub fn watch_supervised_exit(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> std::sync::mpsc::Receiver<TaskExit> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut commands = self.supervised.lock().unwrap_or_else(|e| e.into_inner());
        commands.insert(
            tg,
            SupervisedCommand {
                exit: Some(sender),
                live: HashSet::from([tg]),
                cancelled: false,
            },
        );
        self.has_supervised.store(true, Ordering::Release);
        receiver
    }

    // Inherit supervision from the calling process even for CLONE_PARENT, setsid
    // and double forks. A cancelled command cannot start any more guest children.
    fn supervise_fork(&self, parent: Handle<ThreadGroup>, child: Handle<ThreadGroup>) -> bool {
        if self.has_supervised.load(Ordering::Acquire) {
            let mut commands = self.supervised.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(command) = commands.values_mut().find(|c| c.live.contains(&parent)) {
                if command.cancelled {
                    return false;
                }
                command.live.insert(child);
            }
        }
        true
    }

    fn supervised_exit(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> Option<std::sync::mpsc::Sender<TaskExit>> {
        if !self.has_supervised.load(Ordering::Acquire) {
            return None;
        }
        let mut commands = self.supervised.lock().unwrap_or_else(|e| e.into_inner());
        let (root, cmd) = commands
            .iter_mut()
            .find(|(_, cmd)| cmd.live.contains(&tg))?;
        let root = *root;
        cmd.live.remove(&tg);
        let exit = if root == tg { cmd.exit.take() } else { None };
        if cmd.live.is_empty() {
            commands.remove(&root);
            self.has_supervised
                .store(!commands.is_empty(), Ordering::Release);
        }
        exit
    }

    /// Release supervision after collecting output. On timeout/overflow, fence
    /// further forks and signal the entire command, even after its leader exited.
    pub fn finish_supervised(
        &self,
        root: Handle<ThreadGroup>,
        cancel: bool,
        thread: &RegisteredThread,
    ) {
        let mut commands = self.supervised.lock().unwrap_or_else(|e| e.into_inner());
        if !cancel {
            commands.remove(&root);
            self.has_supervised
                .store(!commands.is_empty(), Ordering::Release);
            return;
        }
        if let Some(command) = commands.get_mut(&root) {
            command.cancelled = true;
            let live: Vec<_> = command.live.iter().copied().collect();
            drop(commands);
            for group in live {
                let _ = self
                    .tasks
                    .queue_group_signal(group, SIGKILL, SigInfo::default(), thread);
                self.vcpus.kick_thread_group(&self.tasks, group);
            }
        }
    }

    /// Run-loop counters summed over every task that has finished.
    pub fn stats(&self) -> RunLoopStats {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hand `task` to the spawner.
    pub fn spawn(self: &Arc<Self>, task: NewTask) -> Result<(), NewTask> {
        self.spawner.spawn(Arc::clone(self), task)
    }

    /// Publish fatal group exit, signal every live group and kick every vCPU.
    pub fn kill_all(&self, thread: &RegisteredThread) {
        self.ending().killed = true;
        let mut groups = HashSet::new();
        for t in self.tasks.alive_tasks() {
            if let Some(meta) = self.tasks.task_meta(thread, t)
                && groups.insert(meta.thread_group)
            {
                self.tasks.initiate_group_exit(
                    meta.thread_group,
                    crate::signal::encode_signal_exit_status(SIGKILL, false),
                );
                let _ = self.tasks.queue_group_signal(
                    meta.thread_group,
                    SIGKILL,
                    SigInfo::default(),
                    thread,
                );
            }
        }
        self.vcpus.kick_all();
    }

    /// The group stop of `tg` began: kick its vCPUs so running threads stop, and
    /// its parent's so it sees `SIGCHLD`.
    pub(crate) fn group_stop_started(&self, tg: Handle<ThreadGroup>) {
        self.vcpus.kick_thread_group(&self.tasks, tg);
        if let Some((parent, _)) = self.tasks.thread_group_tree_info(tg)
            && parent.is_valid()
        {
            self.vcpus.kick_thread_group(&self.tasks, parent);
        }
    }

    /// `task` must exit because another thread of `tg` is in `execve`.
    pub(crate) fn is_zapped(&self, task: Handle<Task>, tg: Handle<ThreadGroup>) -> bool {
        self.exec_count.load(Ordering::Acquire) != 0
            && self
                .execing
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&tg)
                .is_some_and(|&t| t != task)
    }

    /// Claim `tg` for an `execve` by `task`. `false` if another thread got there first.
    fn begin_exec(&self, task: Handle<Task>, tg: Handle<ThreadGroup>) -> bool {
        let mut map = self.execing.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&tg) {
            Some(&t) => t == task,
            None => {
                map.insert(tg, task);
                self.exec_count.fetch_add(1, Ordering::AcqRel);
                true
            }
        }
    }

    fn end_exec(&self, tg: Handle<ThreadGroup>) {
        if self
            .execing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&tg)
            .is_some()
        {
            self.exec_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Wake a sibling out of any blocking wait; the run loop exits it before
    /// delivering this `SIGKILL`, since its group is marked exec-in-progress.
    fn zap(&self, task: Handle<Task>, thread: &RegisteredThread) {
        let _ = self
            .tasks
            .queue_task_signal(task, SIGKILL, SigInfo::default(), thread);
        self.vcpus.kick_task(task);
    }

    pub(crate) fn has_vfork_child(&self, parent: Handle<Task>) -> bool {
        self.vforks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&parent)
    }

    /// Release a `CLONE_VFORK` parent waiting on `child` (child exec or exit).
    fn release_vfork(&self, child: Handle<Task>) {
        let parent = {
            let mut map = self.vforks.lock().unwrap_or_else(|e| e.into_inner());
            let parent = map.iter().find(|(_, c)| **c == child).map(|(p, _)| *p);
            if let Some(p) = parent {
                map.remove(&p);
            }
            parent
        };
        if let Some(p) = parent {
            self.tasks.wake_task(p);
        }
    }

    /// Block a `CLONE_VFORK` parent until its child execs or exits.
    ///
    /// Returns `false` when a stop-the-world request interrupted the wait: the
    /// caller parks at its safe point and calls again.
    pub(crate) fn wait_vfork(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread_group: Handle<ThreadGroup>,
        thread: &mut RegisteredThread,
    ) -> bool {
        let task = owner.handle();
        let saved = self.tasks.blocked_mask(owner);
        self.tasks
            .set_blocked_mask(owner, SigSet(!SigSet::of(SIGKILL).0));
        let done = loop {
            let ticket = self.tasks.prepare_wait(task);
            if !self.has_vfork_child(task)
                || self.tasks.is_group_exiting(thread_group)
                || self.tasks.pending_signals(owner, thread).contains(SIGKILL)
            {
                break true;
            }
            match self
                .tasks
                .wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None)
            {
                WaitResult::InterruptedByStop => break false,
                _ => continue,
            }
        };
        self.tasks.set_blocked_mask(owner, saved);
        if done {
            self.vforks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&task);
        }
        done
    }

    pub(crate) fn mark_files_shared(&self, task: Handle<Task>) {
        self.shared_files_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task);
    }

    fn files_shared(&self, task: Handle<Task>) -> bool {
        self.shared_files_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&task)
    }

    pub(crate) fn take_files_shared(&self, task: Handle<Task>) -> bool {
        self.shared_files_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&task)
    }

    pub(crate) fn set_unshared_files(
        &self,
        task: Handle<Task>,
        files: Arc<FdTable>,
    ) -> Option<Arc<FdTable>> {
        self.unshared_files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task, files)
    }

    pub(crate) fn get_unshared_files(&self, task: Handle<Task>) -> Option<Arc<FdTable>> {
        self.unshared_files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&task)
            .cloned()
    }

    pub(crate) fn take_unshared_files(&self, task: Handle<Task>) -> Option<Arc<FdTable>> {
        self.unshared_files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&task)
    }

    /// Release everything a finished task holds and publish its exit.
    pub fn finish_task(
        &self,
        mut owner: PrivateOwner<Task>,
        thread_group: Handle<ThreadGroup>,
        exit: TaskExit,
        files: Option<Arc<FdTable>>,
        fs_ctx: Option<Handle<FsContext>>,
        thread: &RegisteredThread,
    ) {
        let task = owner.handle();
        let tasks = &*self.tasks;
        let as_handle = tasks
            .task_handles(thread, task)
            .map_or(Handle::INVALID, |h| h.address_space);
        let tid = tasks.task_meta(thread, task).map_or(0, |m| m.tid);

        if matches!(exit, TaskExit::GroupExited(_) | TaskExit::Signaled { .. }) {
            self.vcpus.kick_thread_group(tasks, thread_group);
        }

        let ctid = tasks.clear_child_tid(&owner);
        if ctid != 0 {
            tasks.set_clear_child_tid(&mut owner, 0);
            if self.mm.zero_user(as_handle, ctid, 4).is_ok()
                && let Ok(key) = resolve_futex_key(&*self.mm, as_handle, ctid, false)
            {
                let _ = tasks.futex_table().futex_wake(tasks, key, 1);
            }
        }
        let (head, len) = tasks.get_robust_list(&owner);
        if let Ok(robust) = RobustListState::new(head, len)
            && robust.is_active()
        {
            exit_robust_list_guest(tasks, &*self.mm, as_handle, tid, robust);
        }

        self.release_vfork(task);
        let _ = self.take_files_shared(task);
        if as_handle.is_valid() {
            let _ = self.mm.put_address_space(thread, as_handle);
        }
        if let Some(vfs) = &self.vfs {
            if let Some(table) = self.take_unshared_files(task).and_then(Arc::into_inner) {
                vfs.close_all_fds(thread, &table);
            }
            if let Some(table) = files.and_then(Arc::into_inner) {
                vfs.close_all_fds(thread, &table);
            }
            if let Some(fc) = fs_ctx {
                let _ = tasks.swap_fs_context(task, Handle::INVALID);
                vfs.unpin_fs_context(thread, fc);
            }
        }

        // A thread leaving after `exit_group` or a fatal signal reports the group's status.
        let exit = match tasks.thread_group_exit_status(thread_group) {
            Some((true, raw)) => crate::signal::decode_group_exit_status(raw),
            _ => exit,
        };
        let parent = tasks
            .thread_group_tree_info(thread_group)
            .map_or(Handle::INVALID, |(p, _)| p);
        let status = match exit {
            TaskExit::Exited(c) | TaskExit::GroupExited(c) => ExitStatus::Normal(c),
            TaskExit::Signaled { signo, core_dump } => ExitStatus::Signaled {
                signo,
                core_dumped: core_dump,
            },
        };
        let is_init = thread_group == tasks.init_thread_group();
        let session = tasks
            .thread_group_pgid_sid(thread_group)
            .map(|(_, sid)| sid);
        let tgid = tasks.task_meta(thread, task).map(|m| m.tgid);
        let res = tasks.exit_task_with_status(owner, status, thread);
        if !res.was_last_in_group && !tasks.is_group_exiting(thread_group) {
            tasks.exit_group_stop(thread_group, thread);
        }
        if res.was_last_in_group {
            if let Some(vfs) = &self.vfs {
                vfs.unregister_proc_process(res.tgid);
            }
            if parent.is_valid() {
                self.vcpus.kick_thread_group(tasks, parent);
            }
            if res.orphaned_pgrp_signaled {
                self.vcpus.kick_all();
            }
            for tracee_tg in res.exitkill_signaled {
                self.vcpus.kick_thread_group(tasks, tracee_tg);
            }
            // A session leader takes its controlling terminal with it.
            if let (Some(vfs), Some(sid)) = (&self.vfs, session)
                && tgid == Some(sid)
                && let Some(pty) = vfs.pty_registry().session_tty(sid)
            {
                vfs.pty_registry().disassociate(pty, true, thread);
                vfs.session_clear_tty(sid, Some(pty), thread);
            }
            if let Some(observer) = self.supervised_exit(thread_group) {
                let mut deferred = rvisor_kernel_table::DeferredList::new();
                let _ = tasks.reap_thread_group(thread_group, thread, &mut deferred);
                tasks.drain_deferred_list(&mut deferred, thread, |_| {});
                let _ = observer.send(exit);
            }
            if is_init {
                self.ending().init_exit = Some(exit);
                self.itimers.shutdown();
                self.kill_all(thread);
            }
        }
    }

    fn add_stats(&self, s: RunLoopStats) {
        let mut t = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        t.syscalls += s.syscalls;
        t.faults += s.faults;
        t.traps += s.traps;
        t.kicks += s.kicks;
        t.signals_delivered += s.signals_delivered;
        t.deferred_drained += s.deferred_drained;
        t.stop_parks += s.stop_parks;
    }

    /// Discard a task that never ran (spawn failure).
    pub fn discard_task(&self, task: NewTask, thread: &RegisteredThread) {
        let NewTask {
            owner,
            thread_group,
            files,
            fs_ctx,
            ..
        } = task;
        let is_process = self
            .tasks
            .thread_group_meta(thread, thread_group)
            .is_some_and(|m| m.leader == owner.handle());
        self.finish_task(
            owner,
            thread_group,
            TaskExit::Signaled {
                signo: SIGKILL,
                core_dump: false,
            },
            files,
            fs_ctx,
            thread,
        );
        if is_process {
            let mut deferred = rvisor_kernel_table::DeferredList::new();
            let _ = self
                .tasks
                .reap_thread_group(thread_group, thread, &mut deferred);
            self.tasks
                .drain_deferred_list(&mut deferred, thread, |_| {});
        }
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        self.itimers.shutdown();
    }
}

/// Run one guest task to completion on the calling host thread and `vcpu`,
/// then release its resources and publish its exit to its parent.
pub fn run_guest_task(
    kernel: &Arc<Kernel>,
    task: NewTask,
    vcpu: VcpuId,
    thread: &mut RegisteredThread,
) -> Result<TaskExit, RunLoopError> {
    let NewTask {
        owner,
        thread_group,
        address_space,
        files,
        fs_ctx,
    } = task;
    let handle = owner.handle();
    // Published around `kill_all`'s scan, or by a clone that raced init's death.
    let ending = *kernel.ending();
    if ending.killed || ending.init_exit.is_some() {
        let killed = TaskExit::Signaled {
            signo: SIGKILL,
            core_dump: false,
        };
        kernel.finish_task(owner, thread_group, killed, files, fs_ctx, thread);
        return Ok(killed);
    }
    kernel.vcpus.insert(handle, vcpu);
    if let Some(ref ft) = files {
        kernel
            .task_fd_tables
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle, Arc::downgrade(ft));
    }
    if let Some(fc) = fs_ctx {
        let _ = kernel.tasks.swap_fs_context(handle, fc);
    }
    if let (Some(vfs), Some(ft)) = (&kernel.vfs, &files)
        && let Some(meta) = kernel.tasks.task_meta(thread, handle)
        && meta.tid == meta.tgid
    {
        vfs.register_proc_files(meta.tgid, ft);
    }
    let tgid = kernel
        .tasks
        .thread_group_meta(thread, thread_group)
        .map_or(0, |m| m.tgid);
    let _proc_self = rvisor_kernel_fs::enter_proc_tgid(tgid);

    let space = match kernel.mm.platform_space(address_space) {
        Ok(s) => s,
        Err(_) => {
            kernel.vcpus.remove(handle);
            kernel
                .task_fd_tables
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&handle);
            kernel.finish_task(
                owner,
                thread_group,
                TaskExit::Signaled {
                    signo: SIGKILL,
                    core_dump: false,
                },
                files,
                fs_ctx,
                thread,
            );
            let err = RunLoopError::Platform(rvisor_kernel_core::PlatformError::InvalidArgument);
            kernel.fail_sandbox(err, thread);
            return Err(err);
        }
    };
    let services = RunLoopServices {
        vfs: kernel.vfs.as_deref(),
        fd_table: files.as_ref(),
        fs_ctx,
        net: kernel.net.as_ref(),
        kernel: Some(kernel),
    };
    let res = run_task_loop_with_services(
        kernel.platform.as_ref(),
        kernel.mm.as_ref(),
        &kernel.tasks,
        vcpu,
        space,
        owner,
        thread_group,
        address_space,
        thread,
        &mut TraceHooks {
            trace: kernel.syscall_trace.get(),
            tid: kernel.tasks.task_meta(thread, handle).map_or(0, |m| m.tid),
            args: SyscallArgs::default(),
        },
        services,
    );
    kernel.vcpus.remove(handle);
    kernel
        .task_fd_tables
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&handle);
    match res {
        Ok(outcome) => {
            kernel.add_stats(outcome.stats);
            kernel.finish_task(
                outcome.owner,
                thread_group,
                outcome.exit,
                files,
                fs_ctx,
                thread,
            );
            Ok(outcome.exit)
        }
        Err(err) => {
            // The run loop dropped the task's owner: the sandbox cannot continue.
            let as_now = kernel
                .tasks
                .task_handles(thread, handle)
                .map_or(Handle::INVALID, |h| h.address_space);
            if as_now.is_valid() {
                let _ = kernel.mm.put_address_space(thread, as_now);
            }
            if let Some(vfs) = &kernel.vfs {
                if let Some(table) = kernel.take_unshared_files(handle).and_then(Arc::into_inner) {
                    vfs.close_all_fds(thread, &table);
                }
                if let Some(table) = files.and_then(Arc::into_inner) {
                    vfs.close_all_fds(thread, &table);
                }
                if let Some(fc) = fs_ctx {
                    let _ = kernel.tasks.swap_fs_context(handle, Handle::INVALID);
                    vfs.unpin_fs_context(thread, fc);
                }
            }
            kernel.fail_sandbox(err, thread);
            Err(err)
        }
    }
}

/// Copy-based futex word access for robust-list cleanup at thread exit.
/// Resolve the futex key for `(as_handle, uaddr, private)` outside all kernel locks.
///
/// For `private == true`, returns `FutexKey::Private` directly without touching
/// guest memory (matching Linux, which allows e.g. `uaddr1 == NULL` in private
/// `FUTEX_WAKE_OP`). For `private == false`, resolves the VMA/backing via
/// `GuestMm::resolve_shared_futex_key`, faulting in unmaterialized anonymous
/// `MAP_SHARED` pages if needed.
pub(crate) fn resolve_futex_key(
    mm: &dyn GuestMm,
    as_handle: Handle<AddressSpace>,
    uaddr: u64,
    private: bool,
) -> Result<FutexKey, Errno> {
    if (uaddr & 3) != 0 {
        return Err(Errno::EINVAL);
    }
    if private {
        return Ok(FutexKey::Private {
            address_space: as_handle,
            uaddr,
        });
    }
    for _ in 0..64 {
        match mm.resolve_shared_futex_key(as_handle, uaddr) {
            Ok(Some(rvisor_kernel_mm::SharedFutexBacking::PrivateMapping)) => {
                return Ok(FutexKey::SharedPrivate {
                    address_space: as_handle,
                    uaddr,
                });
            }
            Ok(Some(rvisor_kernel_mm::SharedFutexBacking::File {
                file_content_id,
                offset,
            })) => {
                return Ok(FutexKey::Shared {
                    backing_id: file_content_id,
                    offset,
                });
            }
            Ok(Some(rvisor_kernel_mm::SharedFutexBacking::SharedAnon { extent_id, offset })) => {
                return Ok(FutexKey::SharedAnon { extent_id, offset });
            }
            Ok(None) => {
                let mut buf = [0u8; 4];
                mm.copy_in(as_handle, uaddr, &mut buf)
                    .map_err(|e| e.to_errno())?;
            }
            Err(rvisor_kernel_mm::MmError::Unsupported) => {
                return Ok(FutexKey::SharedPrivate {
                    address_space: as_handle,
                    uaddr,
                });
            }
            Err(err) => return Err(err.to_errno()),
        }
    }
    Err(Errno::EAGAIN)
}

/// Non-faulting atomic read/CAS view over a single writable guest `u32` word,
/// used during `exit_robust_list_guest` under `AddressSpaceActive` shared (100)
/// before acquiring `FutexBucket` (140).
struct RobustWordMem<'a> {
    load: &'a crate::ctx::GuestU32Reader<'a>,
    cas: &'a crate::ctx::GuestU32Cas<'a>,
    uaddr: u64,
}

impl GuestFutexMemory for RobustWordMem<'_> {
    fn load_u32_nonfaulting(&self, uaddr: u64) -> Result<u32, FutexMemError> {
        if uaddr != self.uaddr {
            return Err(FutexMemError::WouldFault);
        }
        (self.load)(uaddr).ok_or(FutexMemError::WouldFault)
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        uaddr: u64,
        expected: u32,
        desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        if uaddr != self.uaddr {
            return Err(FutexMemError::WouldFault);
        }
        (self.cas)(uaddr, expected, desired).ok_or(FutexMemError::WouldFault)
    }
}

fn read_guest_u64(mm: &dyn GuestMm, as_handle: Handle<AddressSpace>, uaddr: u64) -> Option<u64> {
    if (uaddr & 7) != 0 {
        return None;
    }
    let mut b = [0u8; 8];
    mm.copy_in(as_handle, uaddr, &mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

/// Walk a dying thread's robust futex list with zero locks held, marking each
/// futex owned by `tid` with `FUTEX_OWNER_DIED` via `with_writable_u32_word`
/// (preserving strict lock order `AddressSpaceActive (100) < FutexBucket (140)`)
/// and waking a waiting task outside all locks.
fn exit_robust_list_guest(
    tasks: &TaskTables,
    mm: &dyn GuestMm,
    as_handle: Handle<AddressSpace>,
    tid: u32,
    robust: RobustListState,
) {
    if !robust.is_active() || tid == 0 {
        return;
    }
    let head = robust.head;
    let Some(mut entry) = read_guest_u64(mm, as_handle, head) else {
        return;
    };
    let Some(offset_addr) = head.checked_add(8) else {
        return;
    };
    let Some(futex_offset_raw) = read_guest_u64(mm, as_handle, offset_addr) else {
        return;
    };
    let futex_offset = futex_offset_raw as i64;
    let Some(pending_ptr_addr) = head.checked_add(16) else {
        return;
    };
    let Some(pending_raw) = read_guest_u64(mm, as_handle, pending_ptr_addr) else {
        return;
    };
    let pending_is_pi = (pending_raw & 1) != 0;
    let pending_addr = pending_raw & !1u64;

    let mut count = 0usize;
    while (entry & !1u64) != head && count < rvisor_kernel_task::ROBUST_LIST_LIMIT {
        let entry_is_pi = (entry & 1) != 0;
        let curr = entry & !1u64;
        if curr == 0 {
            break;
        }
        let Some(next_entry) = read_guest_u64(mm, as_handle, curr) else {
            break;
        };
        if curr != pending_addr {
            let uaddr = curr.wrapping_add(futex_offset as u64);
            handle_robust_futex_death_guest(tasks, mm, as_handle, tid, uaddr, entry_is_pi);
        }
        if (next_entry & !1u64) == curr {
            break;
        }
        entry = next_entry;
        count += 1;
    }

    if pending_addr != 0 && pending_addr != head {
        let uaddr = pending_addr.wrapping_add(futex_offset as u64);
        handle_robust_futex_death_guest(tasks, mm, as_handle, tid, uaddr, pending_is_pi);
    }
}

fn handle_robust_futex_death_guest(
    tasks: &TaskTables,
    mm: &dyn GuestMm,
    as_handle: Handle<AddressSpace>,
    tid: u32,
    uaddr: u64,
    is_pi: bool,
) {
    if (uaddr & 3) != 0 {
        return;
    }
    let Ok(key) = resolve_futex_key(mm, as_handle, uaddr, false) else {
        return;
    };
    let alt_key = match key {
        FutexKey::SharedPrivate {
            address_space,
            uaddr,
        } => Some(FutexKey::Private {
            address_space,
            uaddr,
        }),
        _ => None,
    };
    let futex = tasks.futex_table();

    for _ in 0..64 {
        let mut res = None;
        match mm.with_writable_u32_word(as_handle, uaddr, &mut |load, cas| {
            let mem = RobustWordMem { load, cas, uaddr };
            res = Some(futex.mark_robust_futex_died_locked(tid, key, alt_key, is_pi, uaddr, &mem));
        }) {
            Ok(true) => match res.expect("callback ran") {
                Ok((_, to_wake)) => {
                    if let Some(task) = to_wake {
                        let _ = tasks.wake_task(task);
                    }
                    return;
                }
                Err(rvisor_kernel_task::FutexError::WouldFault(_)) => {
                    if mm
                        .handle_fault(as_handle, uaddr, rvisor_kernel_core::Access::WRITE)
                        .is_err()
                    {
                        return;
                    }
                }
                Err(_) => return,
            },
            Ok(false) => {
                if mm
                    .handle_fault(as_handle, uaddr, rvisor_kernel_core::Access::WRITE)
                    .is_err()
                {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

// ============================================================================
// clone / fork / vfork / clone3
// ============================================================================

/// Decoded arguments shared by `clone`, `clone3`, `fork`, and `vfork`.
#[derive(Copy, Clone, Debug, Default)]
pub struct CloneArgs {
    pub flags: u64,
    pub exit_signal: u64,
    pub stack: u64,
    pub parent_tid: u64,
    pub child_tid: u64,
    pub tls: u64,
}

impl CloneArgs {
    /// `clone(2)` raw register form (`flags` carries `exit_signal` in `CSIGNAL`).
    pub const fn from_clone(
        flags: u64,
        stack: u64,
        parent_tid: u64,
        child_tid: u64,
        tls: u64,
    ) -> Self {
        Self {
            flags: flags & !CSIGNAL,
            exit_signal: flags & CSIGNAL,
            stack,
            parent_tid,
            child_tid,
            tls,
        }
    }
}

/// Common implementation of `clone`, `clone3`, `fork`, and `vfork`.
pub fn do_clone(ctx: &mut SyscallCtx<'_>, args: CloneArgs) -> SyscallOutcome {
    match clone_inner(ctx, args) {
        Ok(tid) => SyscallOutcome::Return(u64::from(tid)),
        Err(e) => SyscallOutcome::Error(e),
    }
}

fn clone_inner(ctx: &mut SyscallCtx<'_>, a: CloneArgs) -> Result<u32, Errno> {
    let kernel = ctx.kernel.ok_or(Errno::ENOSYS)?;
    let flags = a.flags;
    // Namespace creation without `CLONE_NEWUSER` requires `CAP_SYS_ADMIN` (Linux returns `EPERM`).
    if flags & CLONE_NEW_PRIV_NS != 0
        && flags & CLONE_NEWUSER == 0
        && (ctx.tasks.caps(ctx.owner.handle()).effective & (1u64 << CAP_SYS_ADMIN)) == 0
    {
        return Err(Errno::EPERM);
    }
    if flags & !SUPPORTED_CLONE_FLAGS != 0 || a.exit_signal > 64 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_THREAD != 0 && flags & CLONE_SIGHAND == 0 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_SIGHAND != 0 && flags & CLONE_VM == 0 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_CLEAR_SIGHAND != 0 && flags & CLONE_SIGHAND != 0 {
        return Err(Errno::EINVAL);
    }
    if flags & CLONE_PARENT != 0 && flags & CLONE_NEWPID != 0 {
        return Err(Errno::EINVAL);
    }
    // Linux x86-64 `copy_thread` sets the TLS through `ARCH_SET_FS`, which refuses this.
    if flags & CLONE_SETTLS != 0 && ctx.mm.arch() == ArchKind::X86_64 && !is_guest_user_addr(a.tls)
    {
        return Err(Errno::EPERM);
    }
    let tasks = ctx.tasks;
    let thread: &RegisteredThread = ctx.thread;
    let parent_task = ctx.owner.handle();

    if let Some(vcpu) = kernel.vcpus.vcpu_of(parent_task) {
        let _ = sync_fp_from_platform(kernel.platform.as_ref(), vcpu, tasks, ctx.owner);
    }

    let child_as = if flags & CLONE_VM != 0 {
        ctx.mm
            .get_address_space(ctx.address_space)
            .map_err(|e| e.to_errno())?;
        ctx.address_space
    } else {
        ctx.mm
            .fork_address_space(thread, ctx.address_space)
            .map_err(|e| e.to_errno())?
    };
    let mm = ctx.mm;
    let undo_as = |thread: &RegisteredThread| {
        let _ = mm.put_address_space(thread, child_as);
    };

    let files = match (ctx.fd_table, kernel.vfs.as_ref()) {
        (Some(ft), _) if flags & CLONE_FILES != 0 => Some(Arc::clone(ft)),
        (Some(ft), Some(vfs)) => match vfs.clone_fd_table(thread, ft) {
            Ok(t) => Some(t),
            Err(e) => {
                undo_as(thread);
                return Err(e);
            }
        },
        _ => None,
    };
    let fs_ctx = match (ctx.fs_ctx, kernel.vfs.as_ref()) {
        (Some(fc), Some(vfs)) => {
            let r = if flags & CLONE_FS != 0 {
                vfs.fs_contexts().share(thread, fc)
            } else {
                vfs.fs_contexts().clone_context(thread, vfs.mounts(), fc)
            };
            match r {
                Ok(c) => Some(c),
                Err(e) => {
                    if let (Some(t), Some(vfs)) = (files.and_then(Arc::into_inner), &kernel.vfs) {
                        vfs.close_all_fds(thread, &t);
                    }
                    undo_as(thread);
                    return Err(e);
                }
            }
        }
        _ => None,
    };

    let mut handles = tasks.task_handles(thread, parent_task).unwrap_or_default();
    handles.address_space = child_as;
    handles.fs_context = fs_ctx.unwrap_or(Handle::INVALID);
    let ctid = if flags & (CLONE_CHILD_CLEARTID | CLONE_CHILD_SETTID) != 0 {
        a.child_tid
    } else {
        0
    };
    let spawned = if flags & CLONE_THREAD != 0 {
        tasks.clone_thread_with_options(
            ctx.owner,
            ThreadCloneOptions {
                tls: if flags & CLONE_SETTLS != 0 {
                    a.tls
                } else {
                    tasks.tls(ctx.owner)
                },
                stack_sp: (a.stack != 0).then_some(a.stack),
                clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 {
                    ctid
                } else {
                    0
                },
                set_child_tid: if flags & CLONE_CHILD_SETTID != 0 {
                    ctid
                } else {
                    0
                },
                handles: Some(handles),
                ..ThreadCloneOptions::default()
            },
            thread,
        )
    } else {
        tasks.fork_process(
            ctx.owner,
            ForkOptions {
                share_sighand: flags & CLONE_SIGHAND != 0,
                clear_sighand: flags & CLONE_CLEAR_SIGHAND != 0,
                clone_parent: flags & CLONE_PARENT != 0,
                exit_signal: a.exit_signal as i32,
                tls: (flags & CLONE_SETTLS != 0).then_some(a.tls),
                child_sp: (a.stack != 0).then_some(a.stack),
                clear_child_tid: if flags & CLONE_CHILD_CLEARTID != 0 {
                    ctid
                } else {
                    0
                },
                set_child_tid: if flags & CLONE_CHILD_SETTID != 0 {
                    ctid
                } else {
                    0
                },
                handles,
                ..ForkOptions::default()
            },
            thread,
        )
    };
    let spawned = match spawned {
        Ok(s) => s,
        Err(_) => {
            if let Some(vfs) = &kernel.vfs {
                if let Some(t) = files.and_then(Arc::into_inner) {
                    vfs.close_all_fds(thread, &t);
                }
                if let Some(fc) = fs_ctx {
                    vfs.unpin_fs_context(thread, fc);
                }
            }
            undo_as(thread);
            return Err(Errno::EAGAIN);
        }
    };
    let tid = spawned.tid;
    if flags & CLONE_THREAD == 0
        && let Some(vfs) = &kernel.vfs
        && let Some(parent) = tasks.task_meta(thread, parent_task)
        && let Some(mut info) = vfs.proc_processes().process_info(parent.tgid)
    {
        info.fd_table = None;
        vfs.proc_processes().upsert(spawned.tgid, info);
    }

    if flags & CLONE_PARENT_SETTID != 0 {
        let _ = ctx.write_u32(a.parent_tid, tid);
    }
    if flags & CLONE_CHILD_SETTID != 0 {
        let _ = ctx.mm.copy_out(child_as, ctid, &tid.to_le_bytes());
    }
    if flags & CLONE_FILES != 0 && flags & CLONE_THREAD == 0 {
        kernel.mark_files_shared(parent_task);
        kernel.mark_files_shared(spawned.task);
    }
    if flags & CLONE_VFORK != 0 {
        kernel
            .vforks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(parent_task, spawned.task);
    }

    let new_task = NewTask {
        owner: spawned.owner,
        thread_group: spawned.thread_group,
        address_space: child_as,
        files,
        fs_ctx,
    };
    let spawn = if flags & CLONE_THREAD == 0
        && !kernel.supervise_fork(ctx.thread_group, new_task.thread_group)
    {
        Err(new_task)
    } else {
        kernel.spawn(new_task)
    };
    if let Err(back) = spawn {
        kernel
            .vforks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&parent_task);
        kernel.discard_task(back, thread);
        return Err(Errno::EAGAIN);
    }
    Ok(tid)
}

// ============================================================================
// execve
// ============================================================================

/// Upper bound on the bytes of `argv` + `envp` strings (Linux `ARG_MAX` default).
const ARG_MAX: usize = 2 * 1024 * 1024;
/// Longest single `argv` / `envp` string with its NUL (Linux `MAX_ARG_STRLEN`).
const MAX_ARG_STRLEN: usize = 32 * 4096;
/// Upper bound on an executable image read into memory.
const MAX_EXEC_IMAGE: usize = 256 * 1024 * 1024;
const PATH_MAX: usize = 4096;
/// `#!` scripts one `execve` may chain through (Linux `exec_binprm` allows five rewrites).
const MAX_SCRIPT_DEPTH: usize = 5;

fn read_string_array(
    ctx: &SyscallCtx<'_>,
    ptr: u64,
    total: &mut usize,
) -> Result<Vec<Vec<u8>>, Errno> {
    let mut out = Vec::new();
    if ptr == 0 {
        return Ok(out);
    }
    for i in 0u64.. {
        let mut b = [0u8; 8];
        ctx.copy_in(ptr.checked_add(i * 8).ok_or(Errno::EFAULT)?, &mut b)?;
        let p = u64::from_le_bytes(b);
        if p == 0 {
            break;
        }
        let s = ctx
            .read_c_string(p, MAX_ARG_STRLEN - 1)
            .map_err(|e| match e {
                Errno::ENAMETOOLONG => Errno::E2BIG,
                e => e,
            })?;
        *total = total.saturating_add(s.len() + 1 + 8);
        if *total > ARG_MAX {
            return Err(Errno::E2BIG);
        }
        out.push(s);
    }
    Ok(out)
}

/// An executable (or interpreter) opened for loading: a `#!` script keeps only
/// its first line; an ELF image is mapped from its `FileContent` when the
/// filesystem has one, else read whole through the VFS.
struct ExecFile {
    scratch: Arc<FdTable>,
    head: [u8; BINPRM_BUF_SIZE],
    content: Option<Handle<FileContent>>,
    bytes: Vec<u8>,
}

impl ExecFile {
    fn open(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        nofollow: bool,
    ) -> Result<Self, Errno> {
        let flags = if nofollow {
            LookupFlags::EMPTY
        } else {
            LookupFlags::FOLLOW_LAST_SYMLINK
        };
        let target = vfs.lookup_path(thread, fs_ctx, path, flags)?;
        Self::from_path(vfs, thread, fs_ctx, target)
    }

    /// Linux `may_open` + `do_open_execat`: only a regular file with an execute
    /// bit (the guest is root) is opened, so a FIFO or device is never opened.
    fn from_path(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        target: PinnedPath,
    ) -> Result<Self, Errno> {
        let mode = vfs
            .mounts()
            .get_fs_for_thread(thread, target.mount)
            .ok_or(Errno::ENOENT)
            .and_then(|fs| fs.stat_inode(target.inode))
            .map(|st| st.mode);
        let noexec = {
            let pin = thread.pin();
            vfs.mounts()
                .meta_lockfree(&pin, target.mount)
                .is_some_and(|m| MountFlags(m.flags).contains(MountFlags::NOEXEC))
        };
        let refused = match mode {
            Err(e) => Some(e),
            Ok(m) if is_symlink(m) => Some(Errno::ELOOP),
            Ok(m) if !is_reg(m) || m & 0o111 == 0 => Some(Errno::EACCES),
            // Linux `path_noexec`.
            Ok(_) if noexec => Some(Errno::EACCES),
            Ok(_) => None,
        };
        if let Some(e) = refused {
            vfs.unpin_path(thread, target);
            return Err(e);
        }
        let file = vfs.open_pinned_path(thread, fs_ctx, target, OpenFlags::RDONLY)?;
        Self::from_file(vfs, thread, file)
    }

    /// Open the file descriptor `fd` refers to afresh (`AT_EMPTY_PATH`), so an
    /// `O_PATH` or write-only descriptor can be executed.
    fn reopen(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        fd_table: &FdTable,
        fd: i32,
    ) -> Result<Self, Errno> {
        let fd = u32::try_from(fd).map_err(|_| Errno::EBADF)?;
        let pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
        let meta = {
            let pin = thread.pin();
            vfs.file_table().meta_lockfree(&pin, pinned.handle())
        };
        // The file pin keeps the dentry alive until `pin_path` takes its own pins.
        let path = match meta {
            None => Err(Errno::EBADF),
            Some(m) if !m.mount.is_valid() => Err(Errno::EACCES),
            Some(m) => vfs
                .mounts()
                .pin_path(
                    thread,
                    PathHandle {
                        mount: m.mount,
                        dentry: m.dentry,
                        inode: m.inode,
                    },
                )
                .ok_or(Errno::ENOENT),
        };
        vfs.unpin_file(thread, pinned);
        Self::from_path(vfs, thread, fs_ctx, path?)
    }

    fn from_file(vfs: &Vfs, thread: &RegisteredThread, file: PinnedFile) -> Result<Self, Errno> {
        let scratch = FdTable::new(4);
        let fd = match scratch.alloc_fd(file.handle(), false) {
            Ok(fd) => fd,
            Err(e) => {
                vfs.unpin_file(thread, file);
                return Err(e);
            }
        };
        let mut exe = Self {
            scratch,
            head: [0; BINPRM_BUF_SIZE],
            content: None,
            bytes: Vec::new(),
        };
        match exe.load(vfs, thread, fd) {
            Ok(()) => Ok(exe),
            Err(e) => {
                exe.close(vfs, thread);
                Err(e)
            }
        }
    }

    fn load(&mut self, vfs: &Vfs, thread: &RegisteredThread, fd: u32) -> Result<(), Errno> {
        let mut n = 0;
        while n < self.head.len() {
            match vfs.pread(thread, &self.scratch, fd, n as u64, &mut self.head[n..])? {
                0 => break,
                read => n += read,
            }
        }
        if self.script().is_some() {
            return Ok(());
        }
        match vfs.file_content_for_fd(thread, &self.scratch, fd) {
            Ok(Some(fc)) => {
                self.content = Some(fc);
                Ok(())
            }
            _ => self.read_all(vfs, thread, fd),
        }
    }

    fn read_all(&mut self, vfs: &Vfs, thread: &RegisteredThread, fd: u32) -> Result<(), Errno> {
        let mut chunk = vec![0u8; 1 << 20];
        loop {
            match vfs.pread(
                thread,
                &self.scratch,
                fd,
                self.bytes.len() as u64,
                &mut chunk,
            )? {
                0 => return Ok(()),
                n => {
                    self.bytes.extend_from_slice(&chunk[..n]);
                    if self.bytes.len() > MAX_EXEC_IMAGE {
                        return Err(Errno::ENOMEM);
                    }
                }
            }
        }
    }

    fn script(&self) -> Option<Result<Shebang<'_>, Errno>> {
        script::parse(&self.head)
    }

    /// Name of the opened file's directory entry.
    fn name(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<Vec<u8>> {
        let path = self.path(vfs, thread)?;
        Some(path.rsplit('/').next()?.as_bytes().to_vec())
    }

    /// Absolute path of the opened file, as `/proc/<pid>/exe` shows it.
    fn path(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<String> {
        let (_, file) = *self.scratch.list_open_fds().first()?;
        let meta = {
            let pin = thread.pin();
            vfs.file_table().meta_lockfree(&pin, file)?
        };
        vfs.mounts()
            .resolve_dentry_path(thread, meta.mount, meta.dentry)
    }

    fn origin(&self, vfs: &Vfs, thread: &RegisteredThread) -> Option<Arc<VmaOrigin>> {
        let (fd, _) = *self.scratch.list_open_fds().first()?;
        vfs.vma_origin_for_fd(thread, &self.scratch, fd, false, None)
            .ok()?
            .map(Arc::new)
    }

    fn image(&self) -> ElfImage<'_> {
        match self.content {
            Some(fc) => ElfImage::Content(fc),
            None => ElfImage::Bytes(&self.bytes),
        }
    }

    fn close(self, vfs: &Vfs, thread: &RegisteredThread) {
        vfs.close_all_fds(thread, &self.scratch);
    }
}

/// Resolves `PT_INTERP` through the exec'ing task's VFS view.
struct VfsInterp<'a> {
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    fs_ctx: Handle<FsContext>,
    file: Option<ExecFile>,
}

impl InterpResolver for VfsInterp<'_> {
    fn open_interp(&mut self, path: &[u8]) -> Result<ElfImage<'_>, Errno> {
        if let Some(old) = self.file.take() {
            old.close(self.vfs, self.thread);
        }
        let file = ExecFile::open(self.vfs, self.thread, self.fs_ctx, path, false)?;
        Ok(self.file.insert(file).image())
    }

    fn open_interp_with_origin(
        &mut self,
        path: &[u8],
    ) -> Result<(ElfImage<'_>, Option<Arc<VmaOrigin>>), Errno> {
        if let Some(old) = self.file.take() {
            old.close(self.vfs, self.thread);
        }
        let file = ExecFile::open(self.vfs, self.thread, self.fs_ctx, path, false)?;
        let origin = file.origin(self.vfs, self.thread);
        Ok((self.file.insert(file).image(), origin))
    }
}

/// What `execveat` was asked to run.
#[derive(Copy, Clone)]
pub struct ExecTarget {
    pub dirfd: i32,
    pub path_ptr: u64,
    pub flags: u32,
}

/// An executable opened through a task's VFS view, ready to load (the warden's
/// cold boot), `#!` scripts resolved as `execve` resolves them.
pub struct Executable<'a> {
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    fs_ctx: Handle<FsContext>,
    file: Option<ExecFile>,
}

impl<'a> Executable<'a> {
    pub fn open(
        vfs: &'a Vfs,
        thread: &'a RegisteredThread,
        fs_ctx: Handle<FsContext>,
        path: &[u8],
        argv: &mut Vec<Vec<u8>>,
    ) -> Result<Self, Errno> {
        let image = ExecImage {
            exe: ExecFile::open(vfs, thread, fs_ctx, path, false)?,
            filename: path.to_vec(),
            comm: None,
            inaccessible: false,
        };
        if argv.is_empty() {
            argv.push(path.to_vec());
        }
        let file = if image.exe.script().is_some() {
            let mut rewritten = argv.clone();
            let file = resolve_scripts(vfs, thread, fs_ctx, image, &mut rewritten)?;
            *argv = rewritten;
            file
        } else {
            image.exe
        };
        Ok(Self {
            vfs,
            thread,
            fs_ctx,
            file: Some(file),
        })
    }

    /// Load it and its `PT_INTERP` into the empty address space `new_as`.
    pub fn load(
        self,
        elf_mm: &dyn ElfMm,
        new_as: Handle<AddressSpace>,
        spec: &ElfLoadSpec<'_>,
    ) -> Result<LoadedElf, Errno> {
        let mut spec = spec.clone();
        if spec.exe_origin.is_none() {
            spec.exe_origin = self
                .file
                .as_ref()
                .and_then(|f| f.origin(self.vfs, self.thread));
        }
        let mut interp = VfsInterp {
            vfs: self.vfs,
            thread: self.thread,
            fs_ctx: self.fs_ctx,
            file: None,
        };
        let image = self
            .file
            .as_ref()
            .map(ExecFile::image)
            .ok_or(Errno::ENOEXEC)?;
        let res = load_elf64(elf_mm, self.thread, new_as, image, &mut interp, &spec);
        if let Some(f) = interp.file.take() {
            f.close(self.vfs, self.thread);
        }
        res.map_err(|e| e.errno())
    }
}

impl Drop for Executable<'_> {
    fn drop(&mut self) {
        if let Some(f) = self.file.take() {
            f.close(self.vfs, self.thread);
        }
    }
}

/// `execve(path, argv, envp)`.
pub fn do_execve(
    ctx: &mut SyscallCtx<'_>,
    path_ptr: u64,
    argv_ptr: u64,
    envp_ptr: u64,
) -> SyscallOutcome {
    let target = ExecTarget {
        dirfd: AT_FDCWD,
        path_ptr,
        flags: 0,
    };
    do_execveat(ctx, target, argv_ptr, envp_ptr)
}

/// `execveat(dirfd, path, argv, envp, flags)`.
pub fn do_execveat(
    ctx: &mut SyscallCtx<'_>,
    target: ExecTarget,
    argv_ptr: u64,
    envp_ptr: u64,
) -> SyscallOutcome {
    match execve_inner(ctx, target, argv_ptr, envp_ptr) {
        Ok(()) => {
            ctx.fp_restored = true;
            SyscallOutcome::NoWriteReturn
        }
        Err(e) => SyscallOutcome::Error(e),
    }
}

/// The opened executable and the names Linux keeps in `struct linux_binprm`.
struct ExecImage {
    exe: ExecFile,
    /// `bprm->filename`: `AT_EXECFN`, and what a `#!` interpreter is handed.
    filename: Vec<u8>,
    /// `None`: Linux 6.14+ `comm_from_dentry`, the name of the file finally run.
    comm: Option<Vec<u8>>,
    /// `filename` names a close-on-exec descriptor, which no interpreter could open.
    inaccessible: bool,
}

/// Linux `alloc_bprm` + `do_open_execat`: resolve and open the `execveat` target.
fn open_exec_target(
    ctx: &SyscallCtx<'_>,
    vfs: &Vfs,
    fs_ctx: Handle<FsContext>,
    target: ExecTarget,
) -> Result<ExecImage, Errno> {
    let ExecTarget {
        dirfd,
        path_ptr,
        flags,
    } = target;
    let path = ctx.read_c_string(path_ptr, PATH_MAX)?;
    if path.is_empty() && flags & AT_EMPTY_PATH == 0 {
        return Err(Errno::ENOENT);
    }
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return Err(Errno::EINVAL);
    }
    let thread: &RegisteredThread = ctx.thread;
    let by_fd = dirfd != AT_FDCWD && path.first() != Some(&b'/');
    let exe = match (by_fd, path.is_empty()) {
        (true, true) => {
            let fd_table = ctx.fd_table.ok_or(Errno::EBADF)?;
            ExecFile::reopen(vfs, thread, fs_ctx, fd_table, dirfd)?
        }
        (false, true) => ExecFile::open(vfs, thread, fs_ctx, b".", false)?,
        _ => with_at(ctx, dirfd, &path, |vfs, at| {
            let nofollow = flags & AT_SYMLINK_NOFOLLOW != 0;
            ExecFile::open(vfs, thread, at, &path, nofollow)
        })?,
    };
    if !by_fd {
        return Ok(ExecImage {
            exe,
            comm: Some(path.rsplit(|&b| b == b'/').next().unwrap_or(&path).to_vec()),
            filename: path,
            inaccessible: false,
        });
    }
    let mut filename = format!("/dev/fd/{dirfd}").into_bytes();
    let comm = (!path.is_empty()).then(|| {
        filename.push(b'/');
        filename.extend_from_slice(&path);
        path.rsplit(|&b| b == b'/').next().unwrap_or(&path).to_vec()
    });
    let cloexec = ctx
        .fd_table
        .and_then(|t| t.get_fd_flags(dirfd as u32).ok())
        .is_some_and(|f| f & FD_CLOEXEC != 0);
    Ok(ExecImage {
        exe,
        filename,
        comm,
        inaccessible: cloexec,
    })
}

/// Linux `binfmt_script`: while `exe` is a `#!` script, open its interpreter in
/// its place and rewrite `argv` to `interp [arg] script argv[1..]`.
fn resolve_scripts(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    image: ExecImage,
    argv: &mut Vec<Vec<u8>>,
) -> Result<ExecFile, Errno> {
    let ExecImage {
        mut exe,
        filename: mut script,
        inaccessible,
        ..
    } = image;
    for depth in 0.. {
        let line = match exe.script() {
            None => break,
            Some(Ok(_)) if inaccessible => Err(Errno::ENOENT),
            Some(line) => line.map(|l| (l.interp.to_vec(), l.arg.map(<[u8]>::to_vec))),
        };
        let next = line.and_then(|(interp, arg)| {
            // Linux opens an empty name as the working directory, which is EACCES.
            let path = if interp.is_empty() { b"." } else { &interp[..] };
            let file = ExecFile::open(vfs, thread, fs_ctx, path, false)?;
            Ok((interp, arg, file))
        });
        exe.close(vfs, thread);
        let (interp, arg, file) = next?;
        if depth == MAX_SCRIPT_DEPTH {
            file.close(vfs, thread);
            return Err(Errno::ELOOP);
        }
        *argv = [interp.clone()]
            .into_iter()
            .chain(arg)
            .chain([std::mem::replace(&mut script, interp)])
            .chain(argv.drain(..).skip(1))
            .collect();
        exe = file;
    }
    Ok(exe)
}

fn execve_inner(
    ctx: &mut SyscallCtx<'_>,
    target: ExecTarget,
    argv_ptr: u64,
    envp_ptr: u64,
) -> Result<(), Errno> {
    let kernel = ctx.kernel.ok_or(Errno::ENOSYS)?;
    let (vfs, fs_ctx) = match (kernel.vfs.as_ref(), ctx.fs_ctx) {
        (Some(v), Some(f)) => (v, f),
        _ => return Err(Errno::ENOENT),
    };
    let image = open_exec_target(ctx, vfs, fs_ctx, target)?;
    let mut total = 0usize;
    let strings = read_string_array(ctx, argv_ptr, &mut total)
        .and_then(|argv| Ok((argv, read_string_array(ctx, envp_ptr, &mut total)?)));
    let (mut argv, envp) = match strings {
        Ok(s) => s,
        Err(e) => {
            image.exe.close(vfs, ctx.thread);
            return Err(e);
        }
    };
    if argv.is_empty() {
        argv.push(Vec::new());
    }
    let (path, comm) = (image.filename.clone(), image.comm.clone());
    let exe = resolve_scripts(vfs, ctx.thread, fs_ctx, image, &mut argv)?;
    let exe_path = exe.path(vfs, ctx.thread);
    let comm = comm
        .or_else(|| exe.name(vfs, ctx.thread))
        .unwrap_or_default();
    let Some(elf_mm) = ctx.mm.elf_mm() else {
        exe.close(vfs, ctx.thread);
        return Err(Errno::ENOSYS);
    };
    let new_as = match ctx.mm.create_address_space(ctx.thread) {
        Ok(a) => a,
        Err(e) => {
            exe.close(vfs, ctx.thread);
            return Err(e.to_errno());
        }
    };
    let argv_refs: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    let envp_refs: Vec<&[u8]> = envp.iter().map(Vec::as_slice).collect();
    let mut spec = ElfLoadSpec::new(&argv_refs, &envp_refs);
    kernel.apply_exec_stack_limit(ctx.thread_group, &mut spec);
    spec.execfn = Some(&path);
    spec.exe_origin = exe.origin(vfs, ctx.thread);
    spec.vdso_base = ctx.mm.vdso_base();
    (spec.hwcap, spec.hwcap2) = kernel.guest_hwcap();
    if let Some(h) = rvisor_kernel_core::try_host() {
        let _ = h.fill_random(&mut spec.random);
    }
    let mut interp = VfsInterp {
        vfs,
        thread: ctx.thread,
        fs_ctx,
        file: None,
    };
    let res = load_elf64(elf_mm, ctx.thread, new_as, exe.image(), &mut interp, &spec);
    if let Some(f) = interp.file.take() {
        f.close(vfs, ctx.thread);
    }
    exe.close(vfs, ctx.thread);
    let loaded = match res {
        Ok(l) => l,
        Err(e) => {
            let _ = ctx.mm.put_address_space(ctx.thread, new_as);
            return Err(e.errno());
        }
    };

    // Kill sibling threads and wait for them to leave. A sibling that is
    // exec'ing too wins or loses here; the loser exits from the run loop.
    let me = ctx.owner.handle();
    let tg = ctx.thread_group;
    let tasks = ctx.tasks;
    // Counted before the claim: every other thread alive now dies by it, zapped or not.
    let alone = tasks.thread_group_live_tasks(tg) == Some(1);
    if !kernel.begin_exec(me, tg) {
        let _ = ctx.mm.put_address_space(ctx.thread, new_as);
        return Err(Errno::EINTR);
    }
    for t in tasks.thread_group_tasks(tg).unwrap_or_default() {
        if t != me {
            kernel.zap(t, ctx.thread);
        }
    }
    let waited = tasks.wait_for_group_threads_exit(ctx.owner, 1, ctx.thread);
    if waited.is_err() || tasks.thread_group_live_tasks(tg).is_some_and(|n| n > 1) {
        // Host failure mid de-thread: siblings still hold their zap `SIGKILL`,
        // so the process cannot continue (Linux's `de_thread` failure is fatal too).
        tasks.initiate_group_exit(tg, crate::signal::encode_signal_exit_status(SIGKILL, false));
        kernel.end_exec(tg);
        let _ = ctx.mm.put_address_space(ctx.thread, new_as);
        return Err(Errno::EAGAIN);
    }
    kernel.end_exec(tg);

    // Unshare after siblings exit so their references and the sharers' last fd changes
    // are accounted for. Do it before the image switch so refusal keeps the old image.
    let new_ft = match ctx.fd_table {
        Some(ft) if kernel.files_shared(me) && Arc::strong_count(ft) > 1 => {
            Some(vfs.clone_fd_table(ctx.thread, ft).inspect_err(|_| {
                if !alone {
                    tasks.initiate_group_exit(
                        tg,
                        crate::signal::encode_signal_exit_status(SIGSEGV, false),
                    );
                }
                let _ = ctx.mm.put_address_space(ctx.thread, new_as);
            })?)
        }
        _ => None,
    };

    let old_as = tasks
        .swap_address_space(me, new_as)
        .unwrap_or(ctx.address_space);
    ctx.address_space = new_as;
    let _ = ctx.mm.put_address_space(ctx.thread, old_as);
    kernel.release_vfork(me);

    let _ = tasks.execve_reset_signal_handlers(ctx.thread_group, ctx.thread, ctx.deferred);
    {
        let st = tasks.private_state_mut(ctx.owner);
        st.sigaltstack_sp = 0;
        st.sigaltstack_size = 0;
        st.sigaltstack_flags = rvisor_kernel_abi::signal::SS_DISABLE;
        st.clear_child_tid = 0;
    }
    tasks.clear_robust_list(ctx.owner);
    if let Some(ft) = ctx.fd_table {
        kernel.take_files_shared(me);
        if let Some(new_ft) = new_ft {
            vfs.close_on_exec(ctx.thread, &new_ft);
            if let Some(meta) = tasks.task_meta(ctx.thread, me) {
                vfs.register_proc_files(meta.tgid, &new_ft);
            }
            if let Some(old) = kernel
                .set_unshared_files(me, new_ft)
                .and_then(Arc::into_inner)
            {
                vfs.close_all_fds(ctx.thread, &old);
            }
        } else {
            vfs.close_on_exec(ctx.thread, ft);
        }
    }
    tasks.mark_did_exec(tg);
    tasks.set_comm(me, &comm);
    tasks.exec_caps(me);
    if let Some(meta) = tasks.task_meta(ctx.thread, me) {
        let cmdline = argv
            .iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        vfs.proc_processes().update(meta.tgid, |e| {
            e.cmdline = cmdline;
            if let Some(p) = exe_path {
                e.exe = Some(p);
            }
        });
    }
    tasks.restart_record_mut(ctx.owner).clear();
    loaded.install_into_task(tasks, ctx.owner);
    Ok(())
}

// ============================================================================
// wait4 / waitid
// ============================================================================

/// Shared blocking child wait for `wait4` and `waitid`.
///
/// `Ok(None)` means `WNOHANG` found no reportable child.
pub(crate) fn wait_child(
    ctx: &mut SyscallCtx<'_>,
    pid: i32,
    options: u32,
) -> Result<Option<rvisor_kernel_task::WaitChildResult>, SyscallOutcome> {
    use rvisor_kernel_task::WaitChildError;
    match ctx
        .tasks
        .wait_for_child(ctx.owner, pid, options, ctx.thread, ctx.deferred)
    {
        Ok(r) => Ok(r),
        Err(WaitChildError::Errno(e)) => Err(SyscallOutcome::Error(e)),
        Err(WaitChildError::InterruptedBySignal) => {
            Err(SyscallOutcome::Restart(crate::RestartKind::Sys))
        }
        Err(WaitChildError::InterruptedForStop) => {
            Err(SyscallOutcome::Restart(crate::RestartKind::StopTheWorld))
        }
    }
}
