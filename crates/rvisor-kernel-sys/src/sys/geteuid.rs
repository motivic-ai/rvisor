//! `geteuid(2)` — return the calling task's effective user ID.
use rvisor_kernel_arch::arm64::syscall::SYS_GETEUID as SYS_GETEUID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETEUID as SYS_GETEUID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "geteuid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETEUID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETEUID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    SyscallOutcome::Return(u64::from(ctx.tasks.task_credentials(ctx.owner).euid))
}
