//! `time(2)` (x86-64 only) — seconds since the epoch, also stored at `tloc` if non-null.
use rvisor_kernel_task::ClockId;
use rvisor_kernel_arch::x86_64::syscall::SYS_TIME as SYS_TIME_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "time";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_TIME_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let secs = ctx.tasks.now_nanos(ClockId::Realtime) / 1_000_000_000;
    if args.args[0] != 0
        && let Err(err) = ctx.copy_out(args.args[0], &secs.to_le_bytes())
    {
        return err.into();
    }
    SyscallOutcome::Return(secs)
}
