//! `sched_getaffinity(2)` — return the per-task CPU affinity mask intersected
//! with online sandbox CPUs (defaulting to all online CPUs).
//!
//! Returns the number of bytes written (one `unsigned long` of mask), as the raw syscall does.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SCHED_GETAFFINITY as SYS_SCHED_GETAFFINITY_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SCHED_GETAFFINITY as SYS_SCHED_GETAFFINITY_X86_64;

use crate::sys::_task::{SANDBOX_NR_CPUS, online_cpu_mask};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sched_getaffinity";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SCHED_GETAFFINITY_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SCHED_GETAFFINITY_X86_64 as usize);

const MASK_BYTES: u64 = 8;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let len = args.args[1];
    if len < MASK_BYTES || !len.is_multiple_of(MASK_BYTES) {
        return Errno::EINVAL.into();
    }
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
    let online = online_cpu_mask(SANDBOX_NR_CPUS);
    let stored = ctx.tasks.cpu_affinity(target);
    let mask = match stored & online {
        0 => online,
        m => m,
    };
    match ctx.copy_out(args.args[2], &mask.to_le_bytes()) {
        Ok(()) => SyscallOutcome::Return(MASK_BYTES),
        Err(err) => err.into(),
    }
}
