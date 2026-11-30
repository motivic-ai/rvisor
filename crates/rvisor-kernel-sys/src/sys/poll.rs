//! `poll(2)` — x86-64 `poll` delegating to `ppoll` with millisecond timeout.

use rvisor_kernel_arch::x86_64::syscall::SYS_POLL as SYS_POLL_X86_64;

use crate::sys::_sock::{millis_to_deadline, poll_impl, resumed_restart_deadline};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "poll";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_POLL_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let fds_ptr = args.args[0];
    let nfds = args.args[1];
    let timeout_ms = args.args[2] as i32;
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let deadline = resumed_restart_deadline(ctx, current_pc)
        .or_else(|| millis_to_deadline(ctx.tasks, timeout_ms));

    poll_impl(ctx, fds_ptr, nfds, 0, deadline, 0, 8)
}
