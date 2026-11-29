//! `rt_sigsuspend(2)` — atomically replace the blocked mask and wait for a signal.
//!
//! The original mask is parked in `saved_sigmask`: signal delivery writes it into
//! the handler's frame (so `rt_sigreturn` restores it after the handler runs) and
//! returns `-EINTR`; without a handler the call restarts. A stop-the-world unwind
//! restores the mask, keeps the decoded mask in the `RestartRecord`, and resumes
//! without re-reading guest memory.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGSET_SIZE, SigSet};

use crate::sys::_task::{block_until_signal, resumed_stw_arg0};
use rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGSUSPEND as SYS_RT_SIGSUSPEND_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_RT_SIGSUSPEND as SYS_RT_SIGSUSPEND_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rt_sigsuspend";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RT_SIGSUSPEND_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RT_SIGSUSPEND_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if args.args[1] != SIGSET_SIZE as u64 {
        return Errno::EINVAL.into();
    }
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let mask = match resumed_stw_arg0(ctx, current_pc) {
        Some(raw) => SigSet(raw),
        None => match ctx.read_sigset(args.args[0]) {
            Ok(m) => m,
            Err(err) => return err.into(),
        },
    };
    ctx.tasks.restart_record_mut(ctx.owner).clear();
    let _ = ctx.tasks.restore_saved_sigmask(ctx.owner);
    ctx.tasks.enter_saved_sigmask(ctx.owner, mask);
    block_until_signal(ctx, current_pc, mask.0)
}
