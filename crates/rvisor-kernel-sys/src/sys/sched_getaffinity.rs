//! `sched_getaffinity(2)` — every guest task may run on all `SANDBOX_NR_CPUS` CPUs.
//!
//! Returns the number of bytes written (one `unsigned long` of mask), as the raw syscall does.
use rvisor_kernel_abi::errno::Errno;
use crate::sys::_task::SANDBOX_NR_CPUS;
use rvisor_kernel_arch::arm64::syscall::SYS_SCHED_GETAFFINITY as SYS_SCHED_GETAFFINITY_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SCHED_GETAFFINITY as SYS_SCHED_GETAFFINITY_X86_64;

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
    if pid < 0 || (pid > 0 && ctx.tasks.find_task_by_tid(pid as u32).is_none()) {
        return Errno::ESRCH.into();
    }
    let mask: u64 = (1u64 << SANDBOX_NR_CPUS) - 1;
    match ctx.copy_out(args.args[2], &mask.to_le_bytes()) {
        Ok(()) => SyscallOutcome::Return(MASK_BYTES),
        Err(err) => err.into(),
    }
}
