//! `rt_sigqueueinfo(2)` — queue a signal with caller-supplied `siginfo_t` to a process.
//!
//! As on Linux, even root may not forge a kernel (`si_code >= 0`) or `tkill`
//! origin when signalling another process (`EPERM`).
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_TKILL, SIGNAL_MAX};

use crate::sys::_task::{KickTarget, kick_receivers, read_siginfo, self_tgid, signal_sent};
use rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGQUEUEINFO as SYS_RT_SIGQUEUEINFO_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_RT_SIGQUEUEINFO as SYS_RT_SIGQUEUEINFO_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rt_sigqueueinfo";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RT_SIGQUEUEINFO_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RT_SIGQUEUEINFO_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let signo = args.args[1] as i32;
    if !(0..=SIGNAL_MAX).contains(&signo) {
        return Errno::EINVAL.into();
    }
    let mut info = match read_siginfo(ctx, args.args[2]) {
        Ok(info) => info,
        Err(err) => return err.into(),
    };
    if pid <= 0 {
        return Errno::ESRCH.into();
    }
    if pid as u32 != self_tgid(ctx) && (info.code >= 0 || info.code == SI_TKILL) {
        return Errno::EPERM.into();
    }
    info.signo = signo;
    let sent = ctx.tasks.kill_process(pid as u32, signo, info, ctx.thread);
    if let Some(tg) = ctx.tasks.find_thread_group_by_pid(pid as u32) {
        kick_receivers(ctx, KickTarget::Group(tg));
    }
    signal_sent(sent)
}
