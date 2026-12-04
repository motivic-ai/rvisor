//! M2 process model: sandbox-wide [`Kernel`] state, task spawning, `clone`,
//! `execve`, `vfork` completion, and task exit.
//!
//! Every guest task runs [`run_guest_task`] on its own host thread with its own
//! vCPU (the interim one-host-thread-per-guest-thread model). The host thread
//! itself is provided by a [`TaskSpawner`] (the warden, or a test harness), so
//! this crate never creates OS threads (Rule H1).

mod clone;
mod exec;
mod futex;
mod kernel;
mod vcpu;

use std::sync::Arc;

use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_arch::arm64::Regs as Arm64Regs;
use rvisor_kernel_core::VcpuId;
use rvisor_kernel_core::kind::{AddressSpace, FsContext, Task, ThreadGroup};
use rvisor_kernel_fs::FdTable;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};

use crate::runloop::RunLoopServices;
use crate::{
    RunLoopError, RunLoopHooks, SyscallArgs, SyscallCtx, SyscallOutcome, TaskExit,
    run_task_loop_with_services,
};

pub use clone::{
    CLONE_CHILD_CLEARTID, CLONE_CHILD_SETTID, CLONE_CLEAR_SIGHAND, CLONE_DETACHED, CLONE_FILES,
    CLONE_FS, CLONE_IO, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID,
    CLONE_NEWUSER, CLONE_NEWUTS, CLONE_PARENT, CLONE_PARENT_SETTID, CLONE_PIDFD, CLONE_PTRACE,
    CLONE_SETTLS, CLONE_SIGHAND, CLONE_SYSVSEM, CLONE_THREAD, CLONE_UNTRACED, CLONE_VFORK,
    CLONE_VM, CSIGNAL, CloneArgs, do_clone,
};
pub use exec::{ExecTarget, Executable, do_execve, do_execveat};
pub(crate) use futex::resolve_futex_key;
pub use kernel::{Kernel, KernelConfig};
pub use vcpu::VcpuRegistry;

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
    kernel.vcpus().insert(handle, vcpu);
    if let Some(ft) = &files {
        kernel.adopt_task_files(handle, ft);
    }
    if let Some(fc) = fs_ctx {
        let _ = kernel.tasks().swap_fs_context(handle, fc);
    }
    if let (Some(vfs), Some(ft)) = (kernel.vfs(), &files)
        && let Some(meta) = kernel.tasks().task_meta(thread, handle)
        && meta.tid == meta.tgid
    {
        vfs.register_proc_files(meta.tgid, ft);
    }
    drop(files);
    let tgid = kernel
        .tasks()
        .thread_group_meta(thread, thread_group)
        .map_or(0, |m| m.tgid);
    let _proc_self = rvisor_kernel_fs::enter_proc_tgid(tgid);

    let space = match kernel.mm().platform_space(address_space) {
        Ok(s) => s,
        Err(_) => {
            kernel.vcpus().remove(handle);
            kernel.finish_task(
                owner,
                thread_group,
                TaskExit::Signaled {
                    signo: SIGKILL,
                    core_dump: false,
                },
                None,
                fs_ctx,
                thread,
            );
            let err = RunLoopError::Platform(rvisor_kernel_core::PlatformError::InvalidArgument);
            kernel.fail_sandbox(err, thread);
            return Err(err);
        }
    };
    let services = RunLoopServices {
        vfs: kernel.vfs().map(Arc::as_ref),
        fd_table: None,
        fs_ctx,
        net: kernel.net(),
        kernel: Some(kernel),
    };
    let res = run_task_loop_with_services(
        kernel.platform().as_ref(),
        kernel.mm().as_ref(),
        kernel.tasks(),
        vcpu,
        space,
        owner,
        thread_group,
        address_space,
        thread,
        &mut TraceHooks {
            trace: kernel.syscall_trace(),
            tid: kernel
                .tasks()
                .task_meta(thread, handle)
                .map_or(0, |m| m.tid),
            args: SyscallArgs::default(),
        },
        services,
    );
    kernel.vcpus().remove(handle);
    match res {
        Ok(outcome) => {
            kernel.add_stats(outcome.stats);
            kernel.finish_task(
                outcome.owner,
                thread_group,
                outcome.exit,
                None,
                fs_ctx,
                thread,
            );
            Ok(outcome.exit)
        }
        Err(err) => {
            // The run loop dropped the task's owner: the sandbox cannot continue.
            let as_now = kernel
                .tasks()
                .task_handles(thread, handle)
                .map_or(Handle::INVALID, |h| h.address_space);
            if as_now.is_valid() {
                let _ = kernel.mm().put_address_space(thread, as_now);
            }
            kernel.release_task_files(handle, thread);
            if let (Some(vfs), Some(fc)) = (kernel.vfs(), fs_ctx) {
                let _ = kernel.tasks().swap_fs_context(handle, Handle::INVALID);
                vfs.unpin_fs_context(thread, fc);
            }
            kernel.fail_sandbox(err, thread);
            Err(err)
        }
    }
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
