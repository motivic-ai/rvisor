//! `exit(2)` — terminate the calling task.

use rvisor_kernel_arch::arm64::syscall::SYS_EXIT;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "exit";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EXIT as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(60);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let tidptr = ctx.tasks.private_state(ctx.owner).clear_child_tid;
    if tidptr != 0 {
        ctx.tasks.private_state_mut(ctx.owner).clear_child_tid = 0;
        let _ = ctx.mm.zero_user(ctx.address_space, tidptr, 4);
    }
    let code = (args.args[0] as i32) & 0xFF;
    SyscallOutcome::ExitTask(code)
}
