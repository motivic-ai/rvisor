use core::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SIGTERM, SigInfo};
use rvisor_kernel_arch::SignalFrameLayout;
use rvisor_kernel_arch::arm64::Regs as Arm64Regs;
use rvisor_kernel_arch::x86_64::Regs as X86_64Regs;
use rvisor_kernel_core::kind::{FsContext, Task, ThreadGroup};
use rvisor_kernel_core::{Platform, PlatformError, VcpuId};
use rvisor_kernel_fs::{FdTable, Vfs};
use rvisor_kernel_mm::FaultError;
use rvisor_kernel_net::vfs_seam::NetSubsystem;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{DeferredAction, TaskTables};

use crate::process::{Kernel, VcpuRegistry};
use crate::{SyscallArgs, SyscallOutcome};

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

/// Result returned when a task exits [`super::run_task_loop`] or [`super::run_task_loop_with_hooks`].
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

/// Optional zero-cost observability callbacks for [`super::run_task_loop_with_hooks`].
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
        _regs: &Arm64Regs,
        _bypass_seccomp: bool,
    ) {
    }

    /// Invoked right before dispatching an x86-64 guest syscall with native
    /// [`X86_64Regs`] (in addition to [`Self::on_syscall_enter`]).
    fn on_x86_64_syscall_enter(
        &mut self,
        _nr: u64,
        _args: &SyscallArgs,
        _regs: &X86_64Regs,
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
        _handler_regs: &Arm64Regs,
    ) {
    }

    /// Invoked right after a caught signal handler frame is delivered to an x86-64
    /// guest with native [`X86_64Regs`] (in addition to [`Self::on_signal_delivered`]).
    fn on_x86_64_signal_delivered(
        &mut self,
        _signo: i32,
        _layout: &SignalFrameLayout,
        _handler_regs: &X86_64Regs,
    ) {
    }

    /// Invoked for each non-internal [`DeferredAction`] drained with zero kernel locks held.
    fn on_deferred_action(&mut self, _action: DeferredAction) {}
}

/// Zero-sized default [`RunLoopHooks`] implementation (monomorphizes to zero overhead).
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopHooks;

impl RunLoopHooks for NoopHooks {}

/// Optional kernel services attached to [`crate::SyscallCtx`] by [`super::run_task_loop_with_services`].
#[derive(Copy, Clone, Default)]
pub struct RunLoopServices<'a> {
    pub vfs: Option<&'a Vfs>,
    pub fd_table: Option<&'a Arc<FdTable>>,
    pub fs_ctx: Option<Handle<FsContext>>,
    pub net: Option<&'a Arc<NetSubsystem>>,
    pub kernel: Option<&'a Arc<Kernel>>,
}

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
        let deadline = Instant::now().checked_add(timeout);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(exit) = *guard {
                return Some(exit);
            }
            match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return None;
                    }
                    let (new_guard, _) = self
                        .cv
                        .wait_timeout(guard, dl.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = new_guard;
                }
                None => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

/// Thread-safe control handle allowing a control thread (`rvisor-warden` or a
/// test harness) to deliver signals, kick the guest vCPU, and perform graceful
/// `SIGTERM` -> `SIGKILL` termination.
#[derive(Clone)]
pub struct TaskControl {
    platform: Arc<dyn Platform>,
    tasks: Arc<TaskTables>,
    thread_group: Handle<ThreadGroup>,
    vcpu_id: VcpuId,
    exited: Arc<ExitNotify>,
    vcpus: Option<Arc<VcpuRegistry>>,
}

impl TaskControl {
    /// Create a control handle bound to `thread_group` and `vcpu_id`.
    pub fn new(
        platform: Arc<dyn Platform>,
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
            vcpus: None,
        }
    }

    /// Kick every task of the thread group through `vcpus` (multi-task sandboxes)
    /// instead of the single `vcpu_id`.
    pub fn with_vcpus(mut self, vcpus: Arc<VcpuRegistry>) -> Self {
        self.vcpus = Some(vcpus);
        self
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
        let _ = self.kick();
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
        match &self.vcpus {
            Some(v) => {
                v.kick_thread_group(&self.tasks, self.thread_group);
                Ok(())
            }
            None => self.platform.kick(self.vcpu_id),
        }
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
