//! `getitimer(2)` — time left on one of the caller's interval timers.
use rvisor_kernel_arch::arm64::syscall::SYS_GETITIMER;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETITIMER as SYS_GETITIMER_X86_64;

use crate::sys::_itimer::itimerval_bytes;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getitimer";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETITIMER as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETITIMER_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let cur = match ctx.tasks.itimer(ctx.thread_group, args.args[0] as u32) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    match ctx.copy_out(args.args[1], &itimerval_bytes(cur)) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
