//! `set_tid_address(2)` — record `clear_child_tid` pointer and return calling TID.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SET_TID_ADDRESS;
use rvisor_kernel_arch::x86_64::syscall::SYS_SET_TID_ADDRESS as SYS_SET_TID_ADDRESS_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "set_tid_address";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SET_TID_ADDRESS as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SET_TID_ADDRESS_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let tidptr = args.args[0];
    ctx.tasks.private_state_mut(ctx.owner).clear_child_tid = tidptr;
    match ctx.tasks.task_meta(ctx.thread, ctx.owner.handle()) {
        Some(meta) => SyscallOutcome::Return(u64::from(meta.tid)),
        None => SyscallOutcome::Error(Errno::ESRCH),
    }
}
