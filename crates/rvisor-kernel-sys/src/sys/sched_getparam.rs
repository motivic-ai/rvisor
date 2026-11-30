//! `sched_getparam(2)` — query scheduling parameters (`struct sched_param { sched_priority: 0 }`).

use rvisor_kernel_abi::errno::Errno;

use crate::sys::_task::{ARM64_SYS_SCHED_GETPARAM, X86_64_SYS_SCHED_GETPARAM};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_getparam";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_SCHED_GETPARAM);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(X86_64_SYS_SCHED_GETPARAM);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let param_ptr = args.args[1];
    if pid < 0 || param_ptr == 0 {
        return Errno::EINVAL.into();
    }
    if pid > 0 && ctx.tasks.find_task_by_tid(pid as u32).is_none() {
        return Errno::ESRCH.into();
    }
    match ctx.write_i32(param_ptr, 0) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
