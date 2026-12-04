//! `rt_sigaction(2)` — inspect and install per-signal handlers via guest copy.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGSET_SIZE;
use rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGACTION;
use rvisor_kernel_arch::x86_64::syscall::SYS_RT_SIGACTION as SYS_RT_SIGACTION_X86_64;
use rvisor_kernel_task::{is_uncatchable, is_valid_signal};

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rt_sigaction";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RT_SIGACTION as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RT_SIGACTION_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let signo = args.args[0] as i32;
    let act_ptr = args.args[1];
    let oldact_ptr = args.args[2];
    let sigsetsize = args.args[3];

    if sigsetsize != SIGSET_SIZE as u64 {
        return Errno::EINVAL.into();
    }
    if !is_valid_signal(signo) {
        return Errno::EINVAL.into();
    }
    if act_ptr != 0 && is_uncatchable(signo) {
        return Errno::EINVAL.into();
    }

    let new_act = if act_ptr != 0 {
        match ctx.read_sigaction(act_ptr) {
            Ok(act) => Some(act),
            Err(err) => return err.into(),
        }
    } else {
        None
    };

    // When `oldact_ptr` is non-null, query and copy out the previous action
    // BEFORE installing `new_act` so a faulting `oldact_ptr` returns `-EFAULT`
    // without mutating handlers or discarding pending signals (e.g. `SIG_IGN`).
    let mut prev_act = None;
    if oldact_ptr != 0 {
        let old_act = match ctx
            .tasks
            .sigaction(ctx.thread_group, signo, None, ctx.thread)
        {
            Ok(old) => old,
            Err(err) => return err.into(),
        };
        if let Err(err) = ctx.write_sigaction(oldact_ptr, old_act) {
            return err.into();
        }
        prev_act = Some(old_act);
    }

    if new_act.is_some() {
        let installed_old = match ctx
            .tasks
            .sigaction(ctx.thread_group, signo, new_act, ctx.thread)
        {
            Ok(old) => old,
            Err(err) => return err.into(),
        };
        if let Some(prev) = prev_act
            && installed_old != prev
        {
            let _ = ctx.write_sigaction(oldact_ptr, installed_old);
        }
    }

    SyscallOutcome::Return(0)
}
