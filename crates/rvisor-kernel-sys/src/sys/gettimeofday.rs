//! `gettimeofday(2)` — `CLOCK_REALTIME` as a 16-byte `timeval`; `timezone` (8 bytes) is UTC.
use rvisor_kernel_task::ClockId;

use crate::sys::_task::timeval_bytes;
use rvisor_kernel_arch::arm64::syscall::SYS_GETTIMEOFDAY as SYS_GETTIMEOFDAY_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETTIMEOFDAY as SYS_GETTIMEOFDAY_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "gettimeofday";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETTIMEOFDAY_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETTIMEOFDAY_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if args.args[0] != 0
        && let Err(err) =
            ctx.copy_out(args.args[0], &timeval_bytes(ctx.tasks.now_nanos(ClockId::Realtime)))
    {
        return err.into();
    }
    if args.args[1] != 0
        && let Err(err) = ctx.copy_out(args.args[1], &[0u8; 8])
    {
        return err.into();
    }
    SyscallOutcome::Return(0)
}
