//! `setrlimit(2)` — replace one of the caller's resource limits.
use crate::sys::_task::{do_prlimit, read_rlimit};
use rvisor_kernel_arch::arm64::syscall::SYS_SETRLIMIT as SYS_SETRLIMIT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETRLIMIT as SYS_SETRLIMIT_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setrlimit";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETRLIMIT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETRLIMIT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let new = match read_rlimit(ctx, args.args[1]) {
        Ok(l) => l,
        Err(err) => return err.into(),
    };
    let tg = ctx.thread_group;
    match do_prlimit(ctx, tg, args.args[0] as u32, Some(new)) {
        Ok(_) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
