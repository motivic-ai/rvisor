//! `nanosleep(2)` — interruptible absolute-deadline sleep via `rvisor-kernel-task`.
//!
//! - Validates `req` (`tv_sec >= 0`, `0 <= tv_nsec < 1_000_000_000`) -> `-EINVAL`.
//! - Persists decoded args and absolute `CLOCK_MONOTONIC` expiry in `RestartRecord`
//!   so stop-the-world pauses or no-handler restarts never drift and never re-read
//!   guest memory arguments.
//! - On signal interruption, writes remaining time to `rem` (if non-null) through
//!   `rvisor-kernel-mm` (marking R2 dirty pages) and returns `RestartKind::RestartBlock`.
//! - On stop-the-world interruption, leaves `rem` untouched, preserves the armed
//!   absolute expiry in `RestartRecord`, and returns `RestartKind::StopTheWorld`.

use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::syscall::SYS_NANOSLEEP;
use rvisor_kernel_arch::x86_64::syscall::SYS_NANOSLEEP as SYS_NANOSLEEP_X86_64;
use rvisor_kernel_task::{ClockId, SleepResult, timespec_to_nanos};

use crate::signal::restart_record_matches;
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "nanosleep";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_NANOSLEEP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_NANOSLEEP_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let req_ptr = args.args[0];
    let rem_ptr = args.args[1];
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;

    // Only resume an existing `RestartRecord` when BOTH the syscall number AND
    // the post-`svc` PC (`rec.pinned_aux`) match this call site. If an outer
    // syscall's `RestartRecord` is active at a different PC (for example, when
    // a signal handler calls `nanosleep`), snapshot and restore it around our
    // sleep so we never reuse the outer deadline or clobber the outer record.
    let (resuming, saved_rem_ptr, saved_outer_rec) = {
        let rec = *ctx.tasks.restart_record(ctx.owner);
        if restart_record_matches(&rec, ctx.syscall_nr, current_pc) && rec.deadline().is_some() {
            (true, rec.args[2], None)
        } else if rec.is_active() {
            (false, rem_ptr, Some(rec))
        } else {
            (false, rem_ptr, None)
        }
    };

    let sleep_res = if resuming {
        // Restart path: NEVER re-read guest memory `req_ptr`; reuse the armed
        // absolute deadline stored in `RestartRecord`.
        ctx.tasks.sleep_interruptible_resumable(
            ctx.owner,
            ctx.thread,
            ClockId::Monotonic,
            0,
            ctx.syscall_nr,
        )
    } else {
        let req = match ctx.read_timespec(req_ptr) {
            Ok(ts) => ts,
            Err(err) => return err.into(),
        };
        let duration_nanos = match timespec_to_nanos(req) {
            Ok(ns) => ns,
            Err(err) => return err.into(),
        };
        let deadline = ctx
            .tasks
            .clock_rebase()
            .deadline_after(ClockId::Monotonic, duration_nanos);

        // Store decoded arguments, post-`svc` PC, and armed deadline in
        // `RestartRecord` before blocking so any subsequent restart at this PC
        // never re-reads guest memory.
        {
            let rec = ctx.tasks.restart_record_mut(ctx.owner);
            rec.clear();
            rec.arm(
                ctx.syscall_nr,
                rvisor_kernel_task::RestartKind::RestartBlock,
                0,
            );
            rec.pinned_aux = current_pc;
            rec.args[0] = req.tv_sec as u64;
            rec.args[1] = req.tv_nsec as u64;
            rec.args[2] = rem_ptr;
            rec.set_deadline(deadline);
        }

        ctx.tasks.sleep_interruptible_resumable(
            ctx.owner,
            ctx.thread,
            ClockId::Monotonic,
            duration_nanos,
            ctx.syscall_nr,
        )
    };

    match sleep_res {
        SleepResult::Completed => {
            if let Some(outer) = saved_outer_rec {
                *ctx.tasks.restart_record_mut(ctx.owner) = outer;
            }
            SyscallOutcome::Return(0)
        }
        SleepResult::InterruptedByStop { .. } => {
            let rec = ctx.tasks.restart_record_mut(ctx.owner);
            rec.syscall_nr = ctx.syscall_nr;
            rec.pinned_aux = current_pc;
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        SleepResult::InterruptedBySignal { remaining_nanos } => {
            if saved_rem_ptr != 0 {
                let rem = Timespec::from_nanos(remaining_nanos);
                if let Err(err) = ctx.write_timespec(saved_rem_ptr, rem) {
                    match saved_outer_rec {
                        Some(outer) => *ctx.tasks.restart_record_mut(ctx.owner) = outer,
                        None => ctx.tasks.restart_record_mut(ctx.owner).clear(),
                    }
                    return err.into();
                }
            }
            {
                let rec = ctx.tasks.restart_record_mut(ctx.owner);
                rec.syscall_nr = ctx.syscall_nr;
                rec.pinned_aux = current_pc;
                rec.restart_kind = RestartKind::RestartBlock.to_task_kind().to_u32();
                rec.set_bypass_seccomp(true);
            }
            SyscallOutcome::Restart(RestartKind::RestartBlock)
        }
    }
}
