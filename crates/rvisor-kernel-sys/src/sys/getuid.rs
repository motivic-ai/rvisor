//! `getuid(2)` — return the calling task's real user ID.
use rvisor_kernel_arch::arm64::syscall::SYS_GETUID as SYS_GETUID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETUID as SYS_GETUID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getuid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETUID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETUID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    SyscallOutcome::Return(u64::from(ctx.tasks.task_credentials(ctx.owner).ruid))
}
