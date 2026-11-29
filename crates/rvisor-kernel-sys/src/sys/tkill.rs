//! `tkill(2)` — send a thread-directed signal to `tid` (`si_code = SI_TKILL`).
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SI_TKILL;

use crate::sys::_task::{KickTarget, kick_receivers, signal_sent, user_siginfo};
use rvisor_kernel_arch::arm64::syscall::SYS_TKILL as SYS_TKILL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_TKILL as SYS_TKILL_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "tkill";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_TKILL_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_TKILL_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let tid = args.args[0] as i32;
    let signo = args.args[1] as i32;
    if tid <= 0 {
        return Errno::EINVAL.into();
    }
    let info = user_siginfo(ctx, signo, SI_TKILL);
    let sent = ctx.tasks.tkill(tid as u32, signo, info, ctx.thread);
    kick_receivers(ctx, KickTarget::Thread(tid as u32));
    signal_sent(sent)
}
