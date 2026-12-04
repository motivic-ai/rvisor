//! `exit_group(2)` — terminate every task in the calling thread group.

use rvisor_kernel_arch::arm64::syscall::SYS_EXIT_GROUP;
use rvisor_kernel_arch::x86_64::syscall::SYS_EXIT_GROUP as SYS_EXIT_GROUP_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "exit_group";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EXIT_GROUP as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EXIT_GROUP_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let code = (args.args[0] as i32) & 0xFF;
    ctx.tasks.initiate_group_exit(ctx.thread_group, code);
    if let Some(k) = ctx.kernel {
        k.vcpus().kick_thread_group(ctx.tasks, ctx.thread_group);
    }
    SyscallOutcome::ExitGroup(code)
}
