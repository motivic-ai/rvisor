//! `getrlimit(2)` — read one of the caller's resource limits (16-byte `struct rlimit`).
use crate::sys::_task::{do_prlimit, write_rlimit};
use rvisor_kernel_arch::arm64::syscall::SYS_GETRLIMIT as SYS_GETRLIMIT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETRLIMIT as SYS_GETRLIMIT_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getrlimit";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETRLIMIT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETRLIMIT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let tg = ctx.thread_group;
    match do_prlimit(ctx, tg, args.args[0] as u32, None) {
        Ok(lim) => match write_rlimit(ctx, args.args[1], lim) {
            Ok(()) => SyscallOutcome::Return(0),
            Err(err) => err.into(),
        },
        Err(err) => err.into(),
    }
}
