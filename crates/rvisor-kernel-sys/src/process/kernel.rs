//! Sandbox-wide [`Kernel`] state, file-table tracking, supervision, vfork
//! coordination, and task teardown.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rvisor_kernel_abi::signal::{SIGKILL, SigInfo, SigSet};
use rvisor_kernel_core::Platform;
use rvisor_kernel_core::kind::{FsContext, Task, ThreadGroup};
use rvisor_kernel_fs::{FdTable, Vfs};
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{
    ExitStatus, RLIMIT_STACK, RobustListState, TaskTables, WaitKind, WaitResult,
};

use crate::elf::ElfLoadSpec;
use crate::itimer::ItimerTicker;
use crate::{GuestMm, GuestMmProcView, RunLoopError, RunLoopStats, TaskExit};

use super::futex::{exit_robust_list_guest, resolve_futex_key};
use super::vcpu::{PtyKick, VcpuRegistry};
use super::{NewTask, SyscallTrace, TaskSpawner};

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

#[derive(Default)]
struct TaskFiles {
    tables: HashMap<Handle<Task>, Arc<FdTable>>,
    users: HashMap<usize, usize>,
}

impl TaskFiles {
    fn adopt(&mut self, task: Handle<Task>, files: &Arc<FdTable>) {
        self.tables.entry(task).or_insert_with(|| {
            *self.users.entry(Arc::as_ptr(files) as usize).or_default() += 1;
            Arc::clone(files)
        });
    }

    fn release(&mut self, task: Handle<Task>) -> Option<Arc<FdTable>> {
        let files = self.tables.remove(&task)?;
        let key = Arc::as_ptr(&files) as usize;
        let count = self.users.get_mut(&key).expect("registered table");
        *count -= 1;
        if *count != 0 {
            return None;
        }
        self.users.remove(&key);
        debug_assert!(!self.tables.values().any(|t| Arc::ptr_eq(t, &files)));
        Some(files)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Ending {
    /// Exit of init's last thread.
    pub(super) init_exit: Option<TaskExit>,
    /// `kill_all` has begun: a task that starts now never runs.
    pub(super) killed: bool,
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
    files: Mutex<TaskFiles>,
    /// Count of thread groups currently running `execve` de-threading (fast-path
    /// guard for `is_zapped`; authoritative owner is `GroupSignalState::exec_task`
    /// under `tg_signal_lock`).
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
            files: Mutex::default(),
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

    pub(super) fn syscall_trace(&self) -> Option<&SyscallTrace> {
        self.syscall_trace.get()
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

    pub(super) fn net(&self) -> Option<&Arc<NetSubsystem>> {
        self.net.as_ref()
    }

    pub fn vcpus(&self) -> &Arc<VcpuRegistry> {
        &self.vcpus
    }

    /// Active [`FdTable`] for a currently running task, if any.
    pub fn task_fd_table(&self, task: Handle<Task>) -> Option<Arc<FdTable>> {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tables
            .get(&task)
            .cloned()
    }

    /// Count restored tasks before any of their runners can exec or exit.
    pub fn adopt_task_files(&self, task: Handle<Task>, files: &Arc<FdTable>) {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .adopt(task, files);
    }

    /// Every table a live task uses, each once.
    pub fn fd_tables(&self) -> Vec<Arc<FdTable>> {
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::new();
        files
            .tables
            .values()
            .filter(|t| seen.insert(Arc::as_ptr(t)))
            .cloned()
            .collect()
    }

    pub fn fd_table_users(&self, files: &Arc<FdTable>) -> usize {
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .users
            .get(&(Arc::as_ptr(files) as usize))
            .copied()
            .unwrap_or(0)
    }

    pub fn release_task_files(&self, task: Handle<Task>, thread: &RegisteredThread) {
        self.set_task_files(task, None, thread);
    }

    pub(super) fn set_task_files(
        &self,
        task: Handle<Task>,
        replacement: Option<&Arc<FdTable>>,
        thread: &RegisteredThread,
    ) {
        let last = {
            let mut owner = self.files.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(new) = replacement {
                debug_assert!(
                    owner
                        .tables
                        .get(&task)
                        .is_some_and(|old| !Arc::ptr_eq(old, new))
                );
            }
            let last = owner.release(task);
            if let Some(files) = replacement {
                owner.adopt(task, files);
            }
            last
        };
        if let (Some(vfs), Some(table)) = (&self.vfs, last) {
            vfs.close_all_fds(thread, &table);
        }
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

    pub(super) fn ending(&self) -> std::sync::MutexGuard<'_, Ending> {
        self.ending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The first run-loop error of any task before init's exit was recorded.
    pub fn fatal_error(&self) -> Option<RunLoopError> {
        self.fatal_error.get().copied()
    }

    pub(super) fn fail_sandbox(&self, err: RunLoopError, thread: &RegisteredThread) {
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
    pub(super) fn supervise_fork(
        &self,
        parent: Handle<ThreadGroup>,
        child: Handle<ThreadGroup>,
    ) -> bool {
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
        if let Some(files) = &task.files {
            self.adopt_task_files(task.owner.handle(), files);
        }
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
            && self.tasks.group_exec_task(tg).is_some_and(|t| t != task)
    }

    /// Claim `tg` for an `execve` by `task`. `false` if another thread got there first
    /// or the group is already exiting.
    pub(super) fn begin_exec(&self, task: Handle<Task>, tg: Handle<ThreadGroup>) -> bool {
        // Pre-increment before publishing `exec_task` under `tg_signal_lock` so any
        // thread that observes `exec_task` (or loses the race here) is guaranteed to
        // see `exec_count >= 1` in `is_zapped`.
        self.exec_count.fetch_add(1, Ordering::AcqRel);
        if self.tasks.begin_group_exec(tg, task) {
            true
        } else {
            self.exec_count.fetch_sub(1, Ordering::AcqRel);
            false
        }
    }

    pub(super) fn end_exec(&self, tg: Handle<ThreadGroup>) {
        if self.tasks.end_group_exec(tg) {
            self.exec_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Wake a sibling out of any blocking wait; the run loop exits it before
    /// delivering this `SIGKILL`, since its group is marked exec-in-progress.
    pub(super) fn zap(&self, task: Handle<Task>, thread: &RegisteredThread) {
        let _ = self
            .tasks
            .queue_task_signal(task, SIGKILL, SigInfo::default(), thread);
        self.vcpus.kick_task(task);
    }

    pub(super) fn record_vfork(&self, parent: Handle<Task>, child: Handle<Task>) {
        self.vforks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(parent, child);
    }

    pub(super) fn cancel_vfork(&self, parent: Handle<Task>) {
        self.vforks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&parent);
    }

    pub(crate) fn has_vfork_child(&self, parent: Handle<Task>) -> bool {
        self.vforks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&parent)
    }

    /// Release a `CLONE_VFORK` parent waiting on `child` (child exec or exit).
    pub(super) fn release_vfork(&self, child: Handle<Task>) {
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
        if let Some(files) = files {
            self.adopt_task_files(task, &files);
        }
        self.release_task_files(task, thread);
        if as_handle.is_valid() {
            let _ = self.mm.put_address_space(thread, as_handle);
        }
        if let (Some(vfs), Some(fc)) = (&self.vfs, fs_ctx) {
            let _ = tasks.swap_fs_context(task, Handle::INVALID);
            vfs.unpin_fs_context(thread, fc);
        }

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
        for child_tg in res.pdeathsig_signaled {
            self.vcpus.kick_thread_group(tasks, child_tg);
        }
        // The exit decided the group's status under its locks: report what a waiter reads.
        let exit = if res.group_exited {
            crate::signal::decode_wait_status(res.wait_status)
        } else {
            exit
        };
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

    pub(super) fn add_stats(&self, s: RunLoopStats) {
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
