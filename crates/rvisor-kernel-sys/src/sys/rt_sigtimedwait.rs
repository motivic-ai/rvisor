//! `rt_sigtimedwait(2)` — synchronously accept a pending signal from `set`.
//!
//! Dequeues the lowest pending signal in `set` (blocked or not). Otherwise the
//! signals in `set` are unblocked while waiting and recorded as the task's
//! sigwait set (Linux `real_blocked`), so a default-ignored signal such as
//! `SIGCHLD` sent meanwhile is queued rather than discarded; the original mask
//! is restored before returning. Timeout
//! expiry is `EAGAIN`; any other signal is `-EINTR`. A stop-the-world unwind keeps
//! the absolute deadline in the `RestartRecord`.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGSET_SIZE, SigSet};
use rvisor_kernel_task::{ClockId, Deadline, WaitKind, WaitResult, timespec_to_nanos};

use crate::RestartKind;
use crate::sys::_sock::{arm_stw_deadline_restart, clear_matching_restart_record, resumed_restart_deadline};
use crate::sys::_task::write_siginfo;
use rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGTIMEDWAIT as SYS_RT_SIGTIMEDWAIT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_RT_SIGTIMEDWAIT as SYS_RT_SIGTIMEDWAIT_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rt_sigtimedwait";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RT_SIGTIMEDWAIT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RT_SIGTIMEDWAIT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let set_ptr = args.args[0];
    let info_ptr = args.args[1];
    let timeout_ptr = args.args[2];
    if args.args[3] != SIGSET_SIZE as u64 {
        return Errno::EINVAL.into();
    }
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let set = match ctx.read_sigset(set_ptr) {
        Ok(s) => s.without_uncatchable(),
        Err(err) => return err.into(),
    };

    let deadline = match resumed_restart_deadline(ctx, current_pc) {
        Some(dl) => Some(dl),
        None if timeout_ptr == 0 => None,
        None => {
            let ts = match ctx.read_timespec(timeout_ptr) {
                Ok(ts) => ts,
                Err(err) => return err.into(),
            };
            match timespec_to_nanos(ts) {
                Ok(0) => Some(Deadline::new(ClockId::Monotonic, 0)),
                Ok(ns) => Some(
                    ctx.tasks
                        .clock_rebase()
                        .deadline_after(ClockId::Monotonic, ns),
                ),
                Err(err) => return err.into(),
            }
        }
    };
    clear_matching_restart_record(ctx, current_pc);

    if let Some(out) = take_signal(ctx, set, info_ptr) {
        return out;
    }
    if deadline.is_some_and(|dl| dl.expiry_nanos == 0) {
        return Errno::EAGAIN.into();
    }

    let old_mask = ctx.tasks.blocked_mask(ctx.owner);
    ctx.tasks.set_sigwait_set(ctx.owner, set);
    ctx.tasks
        .set_blocked_mask(ctx.owner, SigSet(old_mask.0 & !set.0));
    let task = ctx.owner.handle();
    let result = loop {
        let ticket = ctx.tasks.prepare_wait(task);
        match ctx
            .tasks
            .wait_with_ticket(ctx.owner, ctx.thread, ticket, WaitKind::Interruptible, deadline)
        {
            WaitResult::Woken => continue,
            other => break other,
        }
    };
    ctx.tasks.set_blocked_mask(ctx.owner, old_mask);
    ctx.tasks.set_sigwait_set(ctx.owner, SigSet::EMPTY);

    if let Some(out) = take_signal(ctx, set, info_ptr) {
        return out;
    }
    match result {
        WaitResult::InterruptedByStop => {
            arm_stw_deadline_restart(ctx, current_pc, deadline);
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        WaitResult::TimedOut => Errno::EAGAIN.into(),
        _ => Errno::EINTR.into(),
    }
}

fn take_signal(ctx: &SyscallCtx<'_>, set: SigSet, info_ptr: u64) -> Option<SyscallOutcome> {
    let info = ctx.tasks.dequeue_signal_in_set(ctx.owner, ctx.thread, set)?;
    if info_ptr != 0
        && let Err(err) = write_siginfo(ctx, info_ptr, &info)
    {
        return Some(err.into());
    }
    Some(SyscallOutcome::Return(info.signo as u64))
}
