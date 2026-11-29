//! Task execution loop (`run_task_loop`) and thread-safe sandbox control
//! handle (`TaskControl`) for `rvisor-warden` and tests.
//!
//! # Invariants
//! - Marks the host task thread **offline** for quiescence via
//!   `RegisteredThread::while_offline` around `Platform::run` while **retaining**
//!   `PrivateOwner<Task>` (`OwnershipState::Running`).
//! - Synchronizes `TaskGeneralRegs` and separate `TaskFpState` columns with
//!   `Platform::run` so stop-the-world parks, `rt_sigreturn`, and snapshots
//!   observe exact live CPU state.
//! - Dispatches syscalls strictly through the build-time generated table matching
//!   `platform.caps().arch` (`SYSCALL_TABLE_ARM64` / `SYSCALL_TABLE_X86_64`).
//! - Drains the task's table-backed `DeferredList` on syscall exit with
//!   `held_lock_count() == 0` and passes a quiescent point (`thread.quiesce()`).

use core::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SIGSEGV, SIGTERM, SigInfo};
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_arch::{Arch, ArchKind, Regs, SignalFrameLayout};
use rvisor_kernel_core::kind::{AddressSpace, Task, ThreadGroup};
use rvisor_kernel_core::{Exit, Platform, PlatformError, VcpuId};
use rvisor_kernel_mm::{FaultError, MmManager};
use rvisor_kernel_table::{DeferredList, Handle, PrivateOwner, RegisteredThread, held_lock_count};
use rvisor_kernel_task::{DeferredAction, TaskTables, WaitKind};

use crate::signal::{SignalDeliveryResult, arm_syscall_restart, deliver_pending_signals};
use crate::{
    RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome, dispatch_syscall_arm64,
    dispatch_syscall_x86_64,
};

/// Terminal reason a guest task exited the execution loop.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum TaskExit {
    /// Task exited via `exit(code)` (exit status `code & 0xFF`).
    Exited(i32),
    /// Thread group exited via `exit_group(code)` (exit status `code & 0xFF`).
    GroupExited(i32),
    /// Thread group terminated due to an uncaught fatal signal (`signo`).
    Signaled { signo: i32, core_dump: bool },
}

impl TaskExit {
    /// Return the exit code (`0..=255` for normal exit) or fatal signal number.
    #[inline]
    pub const fn code_or_signal(self) -> i32 {
        match self {
            Self::Exited(c) | Self::GroupExited(c) => c,
            Self::Signaled { signo, .. } => signo,
        }
    }

    /// Returns `true` if the task terminated due to an uncaught signal.
    #[inline]
    pub const fn is_signaled(self) -> bool {
        matches!(self, Self::Signaled { .. })
    }
}

/// Execution counters collected over the lifetime of a task run loop.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RunLoopStats {
    pub syscalls: u64,
    pub faults: u64,
    pub traps: u64,
    pub kicks: u64,
    pub signals_delivered: u64,
    pub deferred_drained: u64,
    pub stop_parks: u64,
}

/// Result returned when a task exits [`run_task_loop`] or [`run_task_loop_with_hooks`].
pub struct RunLoopOutcome {
    /// Exit reason and code/signal.
    pub exit: TaskExit,
    /// Returned private-row owner token so callers may inspect final state
    /// before calling `TaskTables::exit_task`.
    pub owner: PrivateOwner<Task>,
    /// Execution statistics gathered during the run loop.
    pub stats: RunLoopStats,
}

/// Fatal host/platform error returned if the task run loop cannot continue.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RunLoopError {
    Platform(PlatformError),
    Fault(FaultError),
}

impl fmt::Display for RunLoopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Platform(e) => write!(f, "platform error in task run loop: {e}"),
            Self::Fault(e) => write!(f, "unrecoverable fault error in task run loop: {e}"),
        }
    }
}

impl std::error::Error for RunLoopError {}

impl From<PlatformError> for RunLoopError {
    fn from(err: PlatformError) -> Self {
        Self::Platform(err)
    }
}

impl From<FaultError> for RunLoopError {
    fn from(err: FaultError) -> Self {
        Self::Fault(err)
    }
}

/// Optional zero-cost observability callbacks for [`run_task_loop_with_hooks`].
pub trait RunLoopHooks {
    /// Invoked right before dispatching a guest syscall.
    ///
    /// `bypass_seccomp` is `true` when this entry is a kernel-restarted syscall
    /// (`RESTART_FLAG_BYPASS_SECCOMP`) that must not be re-evaluated by a guest
    /// seccomp filter.
    fn on_syscall_enter(
        &mut self,
        _nr: u64,
        _args: &SyscallArgs,
        _regs: &Regs,
        _bypass_seccomp: bool,
    ) {
    }

    /// Invoked right after a syscall handler returns its [`SyscallOutcome`].
    fn on_syscall_exit(&mut self, _nr: u64, _outcome: SyscallOutcome) {}

    /// Invoked right after a caught signal handler frame is written to guest memory
    /// and handler entry registers are installed.
    fn on_signal_delivered(
        &mut self,
        _signo: i32,
        _layout: &SignalFrameLayout,
        _handler_regs: &Regs,
    ) {
    }

    /// Invoked for each non-internal [`DeferredAction`] drained with zero kernel locks held.
    fn on_deferred_action(&mut self, _action: DeferredAction) {}
}

/// Zero-sized default [`RunLoopHooks`] implementation (monomorphizes to zero overhead).
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopHooks;

impl RunLoopHooks for NoopHooks {}

#[derive(Debug, Default)]
struct ExitNotify {
    state: Mutex<Option<TaskExit>>,
    cv: Condvar,
}

impl ExitNotify {
    fn new() -> Self {
        Self::default()
    }

    fn set(&self, exit: TaskExit) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(exit);
            self.cv.notify_all();
        }
    }

    fn get(&self) -> Option<TaskExit> {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_timeout(&self, timeout: Duration) -> Option<TaskExit> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(exit) = *guard {
                return Some(exit);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (new_guard, _) = self
                .cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            guard = new_guard;
        }
    }
}

/// Thread-safe control handle allowing a control thread (`rvisor-warden` or a
/// test harness) to deliver signals, kick the guest vCPU, and perform graceful
/// `SIGTERM` -> `SIGKILL` termination.
pub struct TaskControl<P: Platform> {
    platform: Arc<P>,
    tasks: Arc<TaskTables>,
    thread_group: Handle<ThreadGroup>,
    vcpu_id: VcpuId,
    exited: Arc<ExitNotify>,
}

impl<P: Platform> Clone for TaskControl<P> {
    fn clone(&self) -> Self {
        Self {
            platform: Arc::clone(&self.platform),
            tasks: Arc::clone(&self.tasks),
            thread_group: self.thread_group,
            vcpu_id: self.vcpu_id,
            exited: Arc::clone(&self.exited),
        }
    }
}

impl<P: Platform> TaskControl<P> {
    /// Create a control handle bound to `thread_group` and `vcpu_id`.
    pub fn new(
        platform: Arc<P>,
        tasks: Arc<TaskTables>,
        thread_group: Handle<ThreadGroup>,
        vcpu_id: VcpuId,
    ) -> Self {
        Self {
            platform,
            tasks,
            thread_group,
            vcpu_id,
            exited: Arc::new(ExitNotify::new()),
        }
    }

    /// Queue a thread-group signal (`signo`) and kick the target vCPU so it
    /// exits guest execution promptly to deliver the signal.
    pub fn send_group_signal(
        &self,
        signo: i32,
        info: SigInfo,
        ctrl_thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        let queued = self
            .tasks
            .queue_group_signal(self.thread_group, signo, info, ctrl_thread)?;
        let _ = self.platform.kick(self.vcpu_id);
        Ok(queued)
    }

    /// Deliver `SIGTERM` to the guest thread group and kick the running vCPU.
    pub fn send_sigterm(&self, ctrl_thread: &RegisteredThread) -> Result<bool, Errno> {
        self.send_group_signal(SIGTERM, SigInfo::default(), ctrl_thread)
    }

    /// Deliver `SIGKILL` to the guest thread group and kick the running vCPU.
    pub fn send_sigkill(&self, ctrl_thread: &RegisteredThread) -> Result<bool, Errno> {
        self.send_group_signal(SIGKILL, SigInfo::default(), ctrl_thread)
    }

    /// Interrupt an in-flight [`Platform::run`] on the target vCPU.
    pub fn kick(&self) -> Result<(), PlatformError> {
        self.platform.kick(self.vcpu_id)
    }

    /// Record that the task has exited the run loop, waking any `wait_exit` /
    /// `terminate_graceful` callers.
    pub fn notify_exited(&self, exit: TaskExit) {
        self.exited.set(exit);
    }

    /// Non-blocking query of the recorded exit status, if the task has exited.
    pub fn exit_status(&self) -> Option<TaskExit> {
        self.exited.get()
    }

    /// Wait up to `timeout` for the task to record its [`TaskExit`].
    pub fn wait_exit(&self, timeout: Duration) -> Option<TaskExit> {
        self.exited.wait_timeout(timeout)
    }

    /// Deliver `SIGTERM` + kick, wait up to `grace` for graceful exit, and
    /// escalate to `SIGKILL` + kick if the guest has not exited within `grace`.
    ///
    /// Returns the observed [`TaskExit`] if the task exits before the grace
    /// period (or within a short post-`SIGKILL` wait).
    pub fn terminate_graceful(
        &self,
        grace: Duration,
        ctrl_thread: &RegisteredThread,
    ) -> Option<TaskExit> {
        if let Some(exit) = self.exited.get() {
            return Some(exit);
        }
        let _ = self.send_sigterm(ctrl_thread);
        if let Some(exit) = self.exited.wait_timeout(grace) {
            return Some(exit);
        }
        let _ = self.send_sigkill(ctrl_thread);
        self.exited.wait_timeout(Duration::from_secs(5))
    }
}

/// Drive a guest task through [`Platform::run`] until it exits via `exit`,
/// `exit_group`, or an uncaught fatal signal.
#[allow(clippy::too_many_arguments)]
pub fn run_task_loop<P: Platform>(
    platform: &P,
    mm: &MmManager<P>,
    tasks: &TaskTables,
    vcpu: &mut P::Vcpu,
    pspace: &P::AddressSpace,
    owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &mut RegisteredThread,
) -> Result<RunLoopOutcome, RunLoopError> {
    let mut hooks = NoopHooks;
    run_task_loop_with_hooks(
        platform,
        mm,
        tasks,
        vcpu,
        pspace,
        owner,
        thread_group,
        address_space,
        thread,
        &mut hooks,
    )
}

/// Drive a guest task through [`Platform::run`] with observability [`RunLoopHooks`].
#[allow(clippy::too_many_arguments)]
pub fn run_task_loop_with_hooks<P: Platform, H: RunLoopHooks>(
    platform: &P,
    mm: &MmManager<P>,
    tasks: &TaskTables,
    vcpu: &mut P::Vcpu,
    pspace: &P::AddressSpace,
    mut owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    address_space: Handle<AddressSpace>,
    thread: &mut RegisteredThread,
    hooks: &mut H,
) -> Result<RunLoopOutcome, RunLoopError> {
    let guest_arch = platform.caps().arch;
    let mut stats = RunLoopStats::default();

    loop {
        // 1. Safe point: park for stop-the-world or per-task stop if requested.
        let (returned_owner, parked) = tasks.park_if_stop_requested(owner, thread);
        owner = returned_owner;
        if parked {
            stats.stop_parks += 1;
        }

        // 2. Check if another thread or fatal signal initiated thread-group exit.
        if tasks.is_group_exiting(thread_group) {
            drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
            let code = tasks
                .thread_group_exit_status(thread_group)
                .map_or(0, |(_, status)| status);
            return Ok(RunLoopOutcome {
                exit: TaskExit::GroupExited(code),
                owner,
                stats,
            });
        }

        // 3. Deliver any pending unblocked signal before entering guest execution.
        match deliver_pending_signals(
            mm,
            tasks,
            &mut owner,
            thread_group,
            address_space,
            thread,
            None,
        ) {
            SignalDeliveryResult::None => {}
            SignalDeliveryResult::DeliveredHandler { signo, layout } => {
                stats.signals_delivered += 1;
                let handler_regs = tasks.load_regs(&owner);
                hooks.on_signal_delivered(signo, &layout, &handler_regs);
            }
            SignalDeliveryResult::Terminated { signo, core_dump } => {
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                return Ok(RunLoopOutcome {
                    exit: TaskExit::Signaled { signo, core_dump },
                    owner,
                    stats,
                });
            }
            SignalDeliveryResult::Stopped { .. } => {
                wait_while_stopped(tasks, &owner, thread);
                continue;
            }
        }

        // 4. Drain any pending deferred work with zero kernel locks held and quiesce.
        drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
        thread.quiesce();

        // 5. Run guest code while marked OFFLINE for quiescence (retaining PrivateOwner!).
        let mut regs = tasks.load_regs(&owner);
        debug_assert_eq!(
            held_lock_count(),
            0,
            "task thread must hold zero kernel locks before entering Platform::run"
        );
        let exit = thread.while_offline(|| platform.run(vcpu, pspace, &mut regs))?;
        tasks.store_regs(&mut owner, regs);

        // 6. Handle the platform exit reason.
        match exit {
            Exit::Syscall => {
                stats.syscalls += 1;
                tasks.general_regs_mut(&mut owner).save_orig_x0();

                let nr = Arm64::syscall_nr(&regs);
                let args = SyscallArgs {
                    args: Arm64::syscall_args(&regs),
                };
                let orig_arg0 = regs.general.pt.x[0];

                let bypass_seccomp = {
                    let rec = tasks.restart_record(&owner);
                    rec.is_active() && rec.bypass_seccomp() && rec.syscall_nr == nr
                };
                hooks.on_syscall_enter(nr, &args, &regs, bypass_seccomp);

                // Move the task's table-backed deferred list into the syscall context so
                // both pre-existing and newly queued deferred work drains on syscall exit.
                let mut deferred = core::mem::replace(
                    &mut tasks.private_state_mut(&mut owner).deferred,
                    DeferredList::new(),
                );

                let outcome = {
                    let mut ctx = SyscallCtx {
                        mm,
                        tasks,
                        owner: &mut owner,
                        thread_group,
                        address_space,
                        thread,
                        deferred: &mut deferred,
                        syscall_nr: nr,
                        orig_arg0,
                    };
                    match guest_arch {
                        ArchKind::Arm64 => dispatch_syscall_arm64(nr as usize, &mut ctx, &args),
                        ArchKind::X86_64 => dispatch_syscall_x86_64(nr as usize, &mut ctx, &args),
                    }
                };

                hooks.on_syscall_exit(nr, outcome);

                // Always drain deferred work on syscall exit with zero locks held.
                drain_deferred_list_with_hooks(tasks, &mut deferred, thread, hooks, &mut stats);
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);

                match outcome {
                    SyscallOutcome::Return(val) => {
                        let rec = tasks.restart_record_mut(&mut owner);
                        if rec.is_active() && rec.syscall_nr == nr {
                            rec.clear();
                        }
                        tasks.general_regs_mut(&mut owner).x[0] = val;
                    }
                    SyscallOutcome::Error(errno) => {
                        let rec = tasks.restart_record_mut(&mut owner);
                        if rec.is_active() && rec.syscall_nr == nr {
                            rec.clear();
                        }
                        tasks.general_regs_mut(&mut owner).x[0] = errno.to_syscall_ret();
                    }
                    SyscallOutcome::NoWriteReturn => {
                        // Intentionally preserve restored `x0` (rt_sigreturn) and keep any
                        // outer interrupted syscall's `RestartRecord` intact!
                    }
                    SyscallOutcome::ExitTask(code) => {
                        thread.quiesce();
                        return Ok(RunLoopOutcome {
                            exit: TaskExit::Exited(code),
                            owner,
                            stats,
                        });
                    }
                    SyscallOutcome::ExitGroup(code) => {
                        thread.quiesce();
                        return Ok(RunLoopOutcome {
                            exit: TaskExit::GroupExited(code),
                            owner,
                            stats,
                        });
                    }
                    SyscallOutcome::Restart(RestartKind::StopTheWorld) => {
                        arm_syscall_restart(tasks, &mut owner, RestartKind::StopTheWorld);
                        let (returned_owner, parked) = tasks.park_if_stop_requested(owner, thread);
                        owner = returned_owner;
                        if parked {
                            stats.stop_parks += 1;
                        }
                    }
                    SyscallOutcome::Restart(kind) => {
                        match deliver_pending_signals(
                            mm,
                            tasks,
                            &mut owner,
                            thread_group,
                            address_space,
                            thread,
                            Some(kind),
                        ) {
                            SignalDeliveryResult::None => {}
                            SignalDeliveryResult::DeliveredHandler { signo, layout } => {
                                stats.signals_delivered += 1;
                                let handler_regs = tasks.load_regs(&owner);
                                hooks.on_signal_delivered(signo, &layout, &handler_regs);
                            }
                            SignalDeliveryResult::Terminated { signo, core_dump } => {
                                thread.quiesce();
                                return Ok(RunLoopOutcome {
                                    exit: TaskExit::Signaled { signo, core_dump },
                                    owner,
                                    stats,
                                });
                            }
                            SignalDeliveryResult::Stopped { .. } => {
                                wait_while_stopped(tasks, &owner, thread);
                            }
                        }
                    }
                }

                thread.quiesce();
            }

            Exit::Fault { addr, access } => {
                stats.faults += 1;
                if let Err(err) = mm.handle_fault(address_space, addr, access) {
                    if let Some(siginfo) = err.to_siginfo() {
                        let _ = tasks.force_task_signal(&mut owner, SIGSEGV, siginfo, thread);
                    } else {
                        return Err(RunLoopError::Fault(err));
                    }
                }
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                thread.quiesce();
            }

            Exit::Signal(siginfo) => {
                stats.traps += 1;
                let abi_info = SigInfo::fault(siginfo.signo, siginfo.code, siginfo.addr);
                let _ = tasks.force_task_signal(&mut owner, siginfo.signo, abi_info, thread);
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                thread.quiesce();
            }

            Exit::Kicked => {
                stats.kicks += 1;
                drain_task_deferred_with_hooks(tasks, &mut owner, thread, hooks, &mut stats);
                thread.quiesce();
            }
        }
    }
}

fn drain_deferred_list_with_hooks<H: RunLoopHooks>(
    tasks: &TaskTables,
    deferred: &mut DeferredList,
    thread: &RegisteredThread,
    hooks: &mut H,
    stats: &mut RunLoopStats,
) {
    if deferred.is_empty() {
        return;
    }
    debug_assert_eq!(
        held_lock_count(),
        0,
        "deferred list must only be drained with zero kernel locks held"
    );
    let n = tasks.drain_deferred_list(deferred, thread, |action| {
        hooks.on_deferred_action(action);
    });
    stats.deferred_drained += n as u64;
}

fn drain_task_deferred_with_hooks<H: RunLoopHooks>(
    tasks: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    thread: &RegisteredThread,
    hooks: &mut H,
    stats: &mut RunLoopStats,
) {
    if tasks.private_state(owner).deferred.is_empty() {
        return;
    }
    debug_assert_eq!(
        held_lock_count(),
        0,
        "task deferred list must only be drained with zero kernel locks held"
    );
    let n = tasks.drain_task_deferred(owner, thread, |action| {
        hooks.on_deferred_action(action);
    });
    stats.deferred_drained += n as u64;
}

fn wait_while_stopped(
    tasks: &TaskTables,
    owner: &PrivateOwner<Task>,
    thread: &mut RegisteredThread,
) {
    let ticket = tasks.prepare_wait(owner.handle());
    let _ = tasks.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None);
}
