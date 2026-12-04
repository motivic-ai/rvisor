//! `setitimer(2)` — arm or disarm one of the caller's interval timers. A null
//! new value disarms, as on Linux.
use rvisor_kernel_arch::arm64::syscall::SYS_SETITIMER;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETITIMER as SYS_SETITIMER_X86_64;
use rvisor_kernel_task::ItimerValue;

use crate::sys::_itimer::{arm, itimerval_bytes, read_itimerval};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setitimer";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETITIMER as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETITIMER_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [which, new, old, ..] = args.args;
    let new = if new == 0 {
        ItimerValue::default()
    } else {
        match read_itimerval(ctx, new) {
            Ok(v) => v,
            Err(err) => return err.into(),
        }
    };
    let prev = match arm(ctx, which as u32, new) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    if old != 0
        && let Err(err) = ctx.copy_out(old, &itimerval_bytes(prev))
    {
        return err.into();
    }
    SyscallOutcome::Return(0)
}
