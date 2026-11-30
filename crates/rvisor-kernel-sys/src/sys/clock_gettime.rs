//! `clock_gettime(2)` — read the sandbox's rebased guest clocks (host-backed via
//! `Host`, Rule H1) and write `Timespec` through `rvisor-kernel-mm`.

use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::arm64::syscall::SYS_CLOCK_GETTIME;
use rvisor_kernel_task::ClockId;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "clock_gettime";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CLOCK_GETTIME as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(228);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let clock_id_raw = args.args[0] as i32;
    let tp_ptr = args.args[1];

    let clock = match ClockId::from_raw(clock_id_raw) {
        Ok(c) => c,
        Err(err) => return err.into(),
    };

    let ts = Timespec::from_nanos(ctx.tasks.now_nanos(clock));
    match ctx.write_timespec(tp_ptr, ts) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
