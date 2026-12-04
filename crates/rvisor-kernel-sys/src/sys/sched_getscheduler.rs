//! `sched_getscheduler(2)` — query scheduling policy (every guest task runs under `SCHED_OTHER = 0`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SCHED_GETSCHEDULER;
use rvisor_kernel_arch::x86_64::syscall::SYS_SCHED_GETSCHEDULER as SYS_SCHED_GETSCHEDULER_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_getscheduler";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SCHED_GETSCHEDULER as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SCHED_GETSCHEDULER_X86_64 as usize);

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
