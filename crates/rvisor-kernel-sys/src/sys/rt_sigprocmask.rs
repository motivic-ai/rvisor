//! `rt_sigprocmask(2)` — examine and change the calling task's blocked signal mask.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIG_BLOCK, SIG_SETMASK, SIG_UNBLOCK, SIGSET_SIZE};
use rvisor_kernel_arch::arm64::syscall::SYS_RT_SIGPROCMASK;
use rvisor_kernel_arch::x86_64::syscall::SYS_RT_SIGPROCMASK as SYS_RT_SIGPROCMASK_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "rt_sigprocmask";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RT_SIGPROCMASK as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RT_SIGPROCMASK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let how = args.args[0] as i32;
    let set_ptr = args.args[1];
    let oldset_ptr = args.args[2];
    let sigsetsize = args.args[3];

    if sigsetsize != SIGSET_SIZE as u64 {
        return Errno::EINVAL.into();
    }

    let new_set = if set_ptr != 0 {
        let set = match ctx.read_sigset(set_ptr) {
            Ok(set) => set,
            Err(err) => return err.into(),
        };
        // Validate `how` BEFORE writing `oldset_ptr` or mutating `blocked_mask`.
        if !matches!(how, SIG_BLOCK | SIG_UNBLOCK | SIG_SETMASK) {
            return Errno::EINVAL.into();
        }
        Some(set)
    } else {
        None
    };

    let old_set = ctx.tasks.blocked_mask(ctx.owner);
    if oldset_ptr != 0
        && let Err(err) = ctx.write_sigset(oldset_ptr, old_set)
    {
        return err.into();
    }

    if new_set.is_some()
        && let Err(err) = ctx.tasks.sigprocmask(ctx.owner, how, new_set)
    {
        return err.into();
    }

    SyscallOutcome::Return(0)
}
