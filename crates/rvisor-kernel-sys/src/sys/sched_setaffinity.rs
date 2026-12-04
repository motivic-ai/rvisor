//! `sched_setaffinity(2)` — validate, intersect with online sandbox CPUs, and
//! persist the per-task CPU affinity mask.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SCHED_SETAFFINITY as SYS_SCHED_SETAFFINITY_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SCHED_SETAFFINITY as SYS_SCHED_SETAFFINITY_X86_64;

use crate::sys::_task::{SANDBOX_NR_CPUS, online_cpu_mask};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_setaffinity";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SCHED_SETAFFINITY_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SCHED_SETAFFINITY_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let len = (args.args[1] as usize).min(8);
    let target = if pid == 0 {
        ctx.owner.handle()
    } else if pid < 0 {
        return Errno::ESRCH.into();
    } else {
        match ctx.tasks.find_task_by_tid(pid as u32) {
            Some(task) => task,
            None => return Errno::ESRCH.into(),
        }
    };
    let mut buf = [0u8; 8];
    if let Err(err) = ctx.copy_in(args.args[2], &mut buf[..len]) {
        return err.into();
    }
    let online = online_cpu_mask(SANDBOX_NR_CPUS);
    let new_mask = u64::from_le_bytes(buf) & online;
    if new_mask == 0 {
        return Errno::EINVAL.into();
    }
    match ctx.tasks.set_cpu_affinity(target, new_mask) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
