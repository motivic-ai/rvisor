use std::sync::Arc;

use rvisor_kernel_abi::signal::{SIGKILL, SIGSTOP};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_core::{Platform, PlatformError, VcpuId};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};
use rvisor_kernel_task::{GroupStop, TaskTables, WaitResult};

use crate::process::Kernel;

use super::RunLoopStats;
use super::fp_regs::{fetch_fp_from_platform, sync_fp_to_platform};

#[cfg(test)]
thread_local! {
    pub(super) static STOPPED_WAIT_ITERS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Keep a job-control-stopped (`SIGSTOP`/`SIGTSTP`/`SIGTTIN`/`SIGTTOU`) or
/// ptrace-stopped task stopped until its thread group is continued (`SIGCONT`
/// generated, whatever its disposition or the task's mask; or `PTRACE_CONT` /
/// `PTRACE_DETACH`), `SIGKILL`, or thread-group exit.
///
/// A stop is group state: the first thread to stop the group tells the parent
/// (`SIGCHLD` `CLD_STOPPED`, `WUNTRACED`) and makes every other thread stop; the
/// continue is reported when `SIGCONT` is generated. A terminal stop signal does
/// not stop a member of an orphaned process group: nobody could continue it.
///
/// Stop-the-world pauses (`WaitResult::InterruptedByStop`) park the task at a
/// clean safe point and then RE-ENTER the stopped wait after unparking. The
/// task's real `blocked_mask` is never overwritten during the wait.
#[allow(clippy::too_many_arguments)]
pub(super) fn wait_while_stopped(
    platform: &dyn Platform,
    vcpu: VcpuId,
    tasks: &TaskTables,
    mut owner: PrivateOwner<Task>,
    thread_group: Handle<ThreadGroup>,
    thread: &mut RegisteredThread,
    stats: &mut RunLoopStats,
    signo: i32,
    kernel: Option<&Arc<Kernel>>,
    is_ptrace: bool,
) -> Result<PrivateOwner<Task>, PlatformError> {
    if !is_ptrace
        && signo != SIGSTOP
        && tasks
            .thread_group_pgid_sid(thread_group)
            .is_some_and(|(pgid, _)| tasks.is_orphaned_process_group(pgid))
    {
        return Ok(owner);
    }
    match tasks.enter_task_group_stop(thread_group, owner.handle(), signo, !is_ptrace, thread) {
        GroupStop::Cancelled => return Ok(owner),
        GroupStop::Joined => {}
        GroupStop::Started => {
            if let Some(k) = kernel {
                k.group_stop_started(thread_group);
            }
        }
    }

    loop {
        #[cfg(test)]
        STOPPED_WAIT_ITERS.with(|c| c.set(c.get() + 1));

        // 1. Park at STW safe point if requested; live vCPU FP is always
        //    captured before parking. The task's real `blocked_mask` stays
        //    intact throughout the stop.
        if thread.domain().is_park_requested() || tasks.is_task_stop_requested(owner.handle()) {
            let xstate = fetch_fp_from_platform(platform, vcpu, tasks, &mut owner)?;
            let (returned_owner, parked) = tasks.park_if_stop_requested(owner, thread);
            owner = returned_owner;
            if parked {
                stats.stop_parks += 1;
                sync_fp_to_platform(platform, vcpu, tasks, &owner, xstate.as_deref())?;
            }
        }

        // 2. Capture the wait ticket BEFORE checking group exit, continue, and
        //    `SIGKILL`, so no wake-up is lost.
        let ticket = tasks.prepare_wait(owner.handle());

        if tasks.is_group_exiting(thread_group) || !tasks.is_group_stopped(thread_group) {
            return Ok(owner);
        }

        if tasks.pending_signals(&owner, thread).contains(SIGKILL) {
            return Ok(owner);
        }

        match tasks.wait_while_stopped_with_ticket(&owner, thread, ticket, None) {
            WaitResult::InterruptedByStop
            | WaitResult::InterruptedBySignal
            | WaitResult::Woken
            | WaitResult::TimedOut => continue,
        }
    }
}
