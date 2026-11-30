//! `getitimer(2)` — time left on one of the caller's interval timers.
use crate::sys::_itimer::itimerval_bytes;
use crate::sys::_task::{ARM64_SYS_GETITIMER, X86_64_SYS_GETITIMER};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getitimer";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_GETITIMER);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(X86_64_SYS_GETITIMER);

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
