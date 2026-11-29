//! `get_robust_list(2)` — read a task's robust futex list head and length.
//!
//! Only the caller's own list is readable (`pid` 0 or the caller's TID): the
//! list lives in the task's private row. Another live task is `EPERM`.
use rvisor_kernel_abi::errno::Errno;
use crate::sys::_task::self_tid;
use rvisor_kernel_arch::arm64::syscall::SYS_GET_ROBUST_LIST as SYS_GET_ROBUST_LIST_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GET_ROBUST_LIST as SYS_GET_ROBUST_LIST_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "get_robust_list";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GET_ROBUST_LIST_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GET_ROBUST_LIST_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let head_ptr = args.args[1];
    let len_ptr = args.args[2];
    if pid < 0 {
        return Errno::ESRCH.into();
    }
    if pid != 0 && pid as u32 != self_tid(ctx) {
        return if ctx.tasks.find_task_by_tid(pid as u32).is_some() {
            Errno::EPERM.into()
        } else {
            Errno::ESRCH.into()
        };
    }
    let (head, len) = ctx.tasks.get_robust_list(ctx.owner);
    if let Err(err) = ctx.copy_out(head_ptr, &head.to_le_bytes()) {
        return err.into();
    }
    match ctx.copy_out(len_ptr, &len.to_le_bytes()) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
