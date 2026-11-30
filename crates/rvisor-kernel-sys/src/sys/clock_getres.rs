//! `clock_getres(2)` — nanosecond resolution for wall clocks and the scheduler
//! CPU-time clocks, one tick for the sampled `PROF`/`VIRT` CPU clocks.

use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::syscall::SYS_CLOCK_GETRES as SYS_CLOCK_GETRES_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_CLOCK_GETRES as SYS_CLOCK_GETRES_X86_64;
use rvisor_kernel_task::ClockId;

use crate::sys::_cputime::CpuClock;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "clock_getres";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CLOCK_GETRES_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CLOCK_GETRES_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let clock_id_raw = args.args[0] as i32;
    let res_ptr = args.args[1];

    let nanos = match CpuClock::decode(ctx, clock_id_raw, false) {
        Some(Ok(clock)) => clock.resolution_nanos(),
        Some(Err(err)) => return err.into(),
        None => match ClockId::from_raw(clock_id_raw) {
            Ok(_) => 1,
            Err(err) => return err.into(),
        },
    };

    if res_ptr != 0 {
        let res = Timespec {
            tv_sec: 0,
            tv_nsec: nanos,
        };
        if let Err(err) = ctx.write_timespec(res_ptr, res) {
            return err.into();
        }
    }

    SyscallOutcome::Return(0)
}
