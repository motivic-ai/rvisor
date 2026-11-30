//! `clock_nanosleep(2)` — relative or `TIMER_ABSTIME` sleep on `CLOCK_REALTIME`,
//! `CLOCK_MONOTONIC` or `CLOCK_BOOTTIME`.
//!
//! - Relative sleeps behave like `nanosleep`: a signal writes the remaining time
//!   to `rem` and restarts through `ERESTART_RESTARTBLOCK`; the absolute expiry is
//!   kept in the `RestartRecord` so neither a handler-less restart nor a
//!   stop-the-world resume ever lengthens the sleep.
//! - `TIMER_ABSTIME` sleeps return `ERESTARTNOHAND` on a signal and never write `rem`.
//! - Raw and coarse clocks are `EOPNOTSUPP`, CPU-time and unknown clocks `EINVAL`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::time::{CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME, Timespec};
use rvisor_kernel_arch::arm64::syscall::SYS_CLOCK_NANOSLEEP as SYS_CLOCK_NANOSLEEP_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_CLOCK_NANOSLEEP as SYS_CLOCK_NANOSLEEP_X86_64;
use rvisor_kernel_task::{ClockId, SleepResult, timespec_to_nanos};

use crate::signal::restart_record_matches;
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "clock_nanosleep";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CLOCK_NANOSLEEP_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CLOCK_NANOSLEEP_X86_64 as usize);

const TIMER_ABSTIME: u64 = 1;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let clock = match args.args[0] as i32 {
        CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_BOOTTIME => {
            ClockId::from_raw(args.args[0] as i32).expect("supported clock")
        }
        raw if ClockId::from_raw(raw).is_ok() => return Errno::EOPNOTSUPP.into(),
        _ => return Errno::EINVAL.into(),
    };
    let absolute = (args.args[1] & TIMER_ABSTIME) != 0;
    let req_ptr = args.args[2];
    let rem_ptr = args.args[3];

    let nr = ctx.syscall_nr;
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let rec = *ctx.tasks.restart_record(ctx.owner);
    let matches = restart_record_matches(&rec, nr, current_pc);
    let outer = (rec.is_active() && !matches).then_some(rec);

    let deadline = match matches.then(|| rec.deadline()).flatten() {
        Some(saved) => saved,
        None => {
            let req = match ctx.read_timespec(req_ptr) {
                Ok(ts) => ts,
                Err(err) => return err.into(),
            };
            let res = if absolute {
                clock.absolute_timespec(req)
            } else {
                timespec_to_nanos(req).map(|ns| ctx.tasks.clock_rebase().deadline_after(clock, ns))
            };
            match res {
                Ok(dl) => dl,
                Err(err) => return err.into(),
            }
        }
    };

    ctx.tasks.restart_record_mut(ctx.owner).clear();
    let res = ctx
        .tasks
        .sleep_interruptible(ctx.owner, ctx.thread, deadline, nr);

    let kind = match res {
        SleepResult::Completed => {
            if let Some(o) = outer {
                *ctx.tasks.restart_record_mut(ctx.owner) = o;
            }
            return SyscallOutcome::Return(0);
        }
        SleepResult::InterruptedByStop { .. } => RestartKind::StopTheWorld,
        SleepResult::InterruptedBySignal { .. } if absolute => RestartKind::NoHand,
        SleepResult::InterruptedBySignal { remaining_nanos } => {
            if rem_ptr != 0
                && let Err(err) = ctx.write_timespec(rem_ptr, Timespec::from_nanos(remaining_nanos))
            {
                ctx.tasks.restart_record_mut(ctx.owner).clear();
                return err.into();
            }
            RestartKind::RestartBlock
        }
    };
    let rec = ctx.tasks.restart_record_mut(ctx.owner);
    rec.syscall_nr = nr;
    rec.pinned_aux = current_pc;
    if kind != RestartKind::StopTheWorld {
        rec.restart_kind = kind.to_task_kind().to_u32();
        rec.set_bypass_seccomp(true);
    }
    SyscallOutcome::Restart(kind)
}
