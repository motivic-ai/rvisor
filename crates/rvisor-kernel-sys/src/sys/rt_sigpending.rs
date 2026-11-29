//! `rt_sigpending(2)` — report pending signals that are blocked for the caller
//! (task-directed and process-directed). `sigsetsize` may be at most 8.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGSET_SIZE, SigSet};
use rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGPENDING as SYS_RT_SIGPENDING_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_RT_SIGPENDING as SYS_RT_SIGPENDING_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rt_sigpending";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RT_SIGPENDING_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RT_SIGPENDING_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let set_ptr = args.args[0];
    let size = args.args[1];
    if size > SIGSET_SIZE as u64 {
        return Errno::EINVAL.into();
    }
    let pending = ctx.tasks.pending_signals(ctx.owner, ctx.thread);
    let blocked = ctx.tasks.blocked_mask(ctx.owner);
    let set = SigSet(pending.0 & blocked.0);
    match ctx.copy_out(set_ptr, &set.0.to_le_bytes()[..size as usize]) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
