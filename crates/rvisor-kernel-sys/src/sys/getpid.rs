//! `getpid(2)` — return the calling process's thread-group ID (PID).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETPID;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETPID as SYS_GETPID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getpid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETPID as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETPID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    match ctx.tasks.task_meta(ctx.thread, ctx.owner.handle()) {
        Some(meta) => SyscallOutcome::Return(u64::from(meta.tgid)),
        None => SyscallOutcome::Error(Errno::ESRCH),
    }
}
