//! `sched_getscheduler(2)` — query scheduling policy (every guest task runs under `SCHED_OTHER = 0`).

use rvisor_kernel_abi::errno::Errno;

use crate::sys::_task::{ARM64_SYS_SCHED_GETSCHEDULER, X86_64_SYS_SCHED_GETSCHEDULER};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_getscheduler";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_SCHED_GETSCHEDULER);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(X86_64_SYS_SCHED_GETSCHEDULER);

const SCHED_OTHER: u64 = 0;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    if pid < 0 {
        return Errno::EINVAL.into();
    }
    if pid > 0 && ctx.tasks.find_task_by_tid(pid as u32).is_none() {
        return Errno::ESRCH.into();
    }
    SyscallOutcome::Return(SCHED_OTHER)
}
