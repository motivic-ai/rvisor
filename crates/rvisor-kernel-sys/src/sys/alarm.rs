//! `alarm(2)` (x86-64 only) — one-shot `ITIMER_REAL` in whole seconds; returns
//! the seconds left on the previous one, rounded as Linux does.
use rvisor_kernel_arch::x86_64::syscall::SYS_ALARM as SYS_ALARM_X86_64;
use rvisor_kernel_task::{ITIMER_REAL, ItimerValue};

use crate::sys::_itimer::arm;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "alarm";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_ALARM_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let new = ItimerValue {
        value_ns: u64::from(args.args[0] as u32) * 1_000_000_000,
        interval_ns: 0,
    };
    match arm(ctx, ITIMER_REAL, new) {
        Ok(old) => {
            let (sec, ns) = (old.value_ns / 1_000_000_000, old.value_ns % 1_000_000_000);
            let up = (sec == 0 && ns != 0) || ns >= 500_000_000;
            SyscallOutcome::Return(sec + u64::from(up))
        }
        Err(err) => err.into(),
    }
}
