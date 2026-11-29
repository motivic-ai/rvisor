//! `pause(2)` (x86-64 only) — wait for a signal; `-EINTR` after a handler runs.
use crate::sys::_task::block_until_signal;
use rvisor_kernel_arch::x86_64::syscall::SYS_PAUSE as SYS_PAUSE_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "pause";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PAUSE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    ctx.tasks.restart_record_mut(ctx.owner).clear();
    block_until_signal(ctx, current_pc, 0)
}
