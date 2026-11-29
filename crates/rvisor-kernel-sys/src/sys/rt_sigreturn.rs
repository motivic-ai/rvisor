//! `rt_sigreturn(2)` — restore guest register, FP, and signal-mask state from `rt_sigframe`.

use rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGRETURN;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rt_sigreturn";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RT_SIGRETURN as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(15);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    crate::signal::handle_rt_sigreturn(ctx)
}
