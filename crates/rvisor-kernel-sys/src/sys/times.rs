//! `times(2)` — return clock ticks (`USER_HZ`) since boot and fill a 32-byte
//! `struct tms` (all zero: CPU time is not accounted yet). A null buffer is allowed.
use rvisor_kernel_task::ClockId;

use crate::sys::_task::USER_HZ;
use rvisor_kernel_arch::arm64::syscall::SYS_TIMES as SYS_TIMES_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_TIMES as SYS_TIMES_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "times";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_TIMES_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_TIMES_X86_64 as usize);

pub const TMS_SIZE: usize = 32;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if args.args[0] != 0
        && let Err(err) = ctx.copy_out(args.args[0], &[0u8; TMS_SIZE])
    {
        return err.into();
    }
    SyscallOutcome::Return(ClockId::Boottime.now_nanos() / (1_000_000_000 / USER_HZ))
}
