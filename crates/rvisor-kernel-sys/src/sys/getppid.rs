//! `getppid(2)` — return the calling process's parent PID (or `0` for init).

use rvisor_kernel_arch::arm64::syscall::SYS_GETPPID as SYS_GETPPID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETPPID as SYS_GETPPID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getppid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETPPID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETPPID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    let ppid = ctx
        .tasks
        .thread_group_ppid(ctx.thread_group, ctx.thread)
        .unwrap_or(0);
    SyscallOutcome::Return(u64::from(ppid))
}
