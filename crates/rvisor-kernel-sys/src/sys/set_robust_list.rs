//! `set_robust_list(2)` — register the caller's robust futex list head (`len` must be 24).
use rvisor_kernel_arch::arm64::syscall::SYS_SET_ROBUST_LIST as SYS_SET_ROBUST_LIST_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SET_ROBUST_LIST as SYS_SET_ROBUST_LIST_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "set_robust_list";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SET_ROBUST_LIST_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SET_ROBUST_LIST_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    match ctx.tasks.set_robust_list(ctx.owner, args.args[0], args.args[1]) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
