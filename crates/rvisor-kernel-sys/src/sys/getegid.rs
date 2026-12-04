//! `getegid(2)` — return the calling task's effective group ID.
use rvisor_kernel_arch::arm64::syscall::SYS_GETEGID as SYS_GETEGID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETEGID as SYS_GETEGID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getegid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETEGID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETEGID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    SyscallOutcome::Return(u64::from(ctx.tasks.task_credentials(ctx.owner).egid))
}
