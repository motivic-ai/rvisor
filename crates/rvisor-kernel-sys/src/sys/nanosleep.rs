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
use rvisor_kernel_task::{ClockId, SleepResult, timespec_to_nanos};

use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "nanosleep";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_NANOSLEEP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(35);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let req_ptr = args.args[0];
    let rem_ptr = args.args[1];

    let (resuming, saved_rem_ptr) = {
        let rec = ctx.tasks.restart_record(ctx.owner);
        if rec.is_active() && rec.syscall_nr == ctx.syscall_nr && rec.deadline().is_some() {
            (true, rec.args[2])
        } else {
            (false, rem_ptr)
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

        // Store decoded arguments in `RestartRecord` before blocking so any
        // subsequent restart never re-reads guest memory.
        {
            let rec = ctx.tasks.restart_record_mut(ctx.owner);
            rec.args[0] = req.tv_sec as u64;
            rec.args[1] = req.tv_nsec as u64;
            rec.args[2] = rem_ptr;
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
        SleepResult::Completed => SyscallOutcome::Return(0),
        SleepResult::InterruptedByStop { .. } => {
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        SleepResult::InterruptedBySignal { remaining_nanos } => {
            if saved_rem_ptr != 0 {
                let rem = Timespec::from_nanos(remaining_nanos);
                if let Err(err) = ctx.write_timespec(saved_rem_ptr, rem) {
                    ctx.tasks.restart_record_mut(ctx.owner).clear();
                    return err.into();
                }
            }
            {
                let rec = ctx.tasks.restart_record_mut(ctx.owner);
                rec.restart_kind = RestartKind::RestartBlock.to_task_kind().to_u32();
                rec.set_bypass_seccomp(true);
            }
            SyscallOutcome::Restart(RestartKind::RestartBlock)
        }
    }
}
