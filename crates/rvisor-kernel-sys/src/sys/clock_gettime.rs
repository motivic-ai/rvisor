//! `clock_gettime(2)` — read the sandbox's rebased guest clocks (host-backed via
//! `Host`, Rule H1) or a task's CPU-time clock, and write `Timespec` through
//! `rvisor-kernel-mm`.

use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::syscall::SYS_CLOCK_GETTIME;
use rvisor_kernel_arch::x86_64::syscall::SYS_CLOCK_GETTIME as SYS_CLOCK_GETTIME_X86_64;
use rvisor_kernel_task::ClockId;

use crate::sys::_cputime::CpuClock;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "clock_gettime";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CLOCK_GETTIME as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CLOCK_GETTIME_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let clock_id_raw = args.args[0] as i32;
    let ts = match CpuClock::decode(ctx, clock_id_raw, true) {
        Some(Ok(clock)) => Timespec::from_nanos(clock.now_nanos(ctx)),
        Some(Err(err)) => return err.into(),
        None => match ClockId::from_raw(clock_id_raw) {
            Ok(c) => Timespec::from_nanos(ctx.tasks.now_nanos(c)),
            Err(err) => return err.into(),
        },
    };
    match ctx.write_timespec(args.args[1], ts) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
