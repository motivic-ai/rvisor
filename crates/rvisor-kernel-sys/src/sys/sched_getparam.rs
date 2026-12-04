//! `sched_getparam(2)` — query scheduling parameters (`struct sched_param { sched_priority: 0 }`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SCHED_GETPARAM;
use rvisor_kernel_arch::x86_64::syscall::SYS_SCHED_GETPARAM as SYS_SCHED_GETPARAM_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_getparam";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SCHED_GETPARAM as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SCHED_GETPARAM_X86_64 as usize);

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
