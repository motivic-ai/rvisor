//! `sched_setaffinity(2)` — accepted when the mask names at least one guest CPU;
//! placement is not enforced (every guest CPU is equivalent).
use rvisor_kernel_abi::errno::Errno;
use crate::sys::_task::SANDBOX_NR_CPUS;
use rvisor_kernel_arch::arm64::syscall::SYS_SCHED_SETAFFINITY as SYS_SCHED_SETAFFINITY_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SCHED_SETAFFINITY as SYS_SCHED_SETAFFINITY_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_setaffinity";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SCHED_SETAFFINITY_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SCHED_SETAFFINITY_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let len = (args.args[1] as usize).min(8);
    if pid < 0 || (pid > 0 && ctx.tasks.find_task_by_tid(pid as u32).is_none()) {
        return Errno::ESRCH.into();
    }
    let mut buf = [0u8; 8];
    if let Err(err) = ctx.copy_in(args.args[2], &mut buf[..len]) {
        return err.into();
    }
    let valid: u64 = (1u64 << SANDBOX_NR_CPUS) - 1;
    if u64::from_le_bytes(buf) & valid == 0 {
        return Errno::EINVAL.into();
    }
    SyscallOutcome::Return(0)
}
