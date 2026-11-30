//! `setpgid(2)` — move the caller or one of its children into process group `pgid`.
//!
//! `pid`/`pgid` 0 mean the caller / the target's own PID. A session leader cannot
//! move (`EPERM`), and joining another group requires it to exist (`EPERM`).
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SigInfo;

use crate::sys::_task::target_thread_group;
use rvisor_kernel_arch::arm64::syscall::SYS_SETPGID as SYS_SETPGID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETPGID as SYS_SETPGID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setpgid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETPGID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETPGID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let pgid = args.args[1] as i32;
    if pgid < 0 {
        return Errno::EINVAL.into();
    }
    let tg = match target_thread_group(ctx, pid) {
        Ok(tg) => tg,
        Err(err) => return err.into(),
    };
    // Unlike kill/getpgid, setpgid on a non-leader thread's TID is EINVAL.
    if pid > 0 && ctx.tasks.find_thread_group_by_pid(pid as u32).is_none() {
        return Errno::EINVAL.into();
    }
    if tg != ctx.thread_group {
        let is_child = ctx
            .tasks
            .thread_group_children(ctx.thread_group)
            .is_some_and(|c| c.contains(&tg));
        if !is_child {
            return Errno::ESRCH.into();
        }
        if ctx.tasks.did_exec(tg) {
            return Errno::EACCES.into();
        }
    }
    let Some(tgid) = ctx.tasks.thread_group_meta(ctx.thread, tg).map(|m| m.tgid) else {
        return Errno::ESRCH.into();
    };
    let Some((_, sid)) = ctx.tasks.thread_group_pgid_sid(tg) else {
        return Errno::ESRCH.into();
    };
    if sid == tgid {
        return Errno::EPERM.into();
    }
    let new_pgid = if pgid == 0 { tgid } else { pgid as u32 };
    if new_pgid != tgid
        && ctx
            .tasks
            .kill_process_group(new_pgid, 0, SigInfo::default(), ctx.thread)
            .is_err()
    {
        return Errno::EPERM.into();
    }
    match ctx.tasks.set_pgid_with_orphan_check(tg, new_pgid, ctx.thread) {
        Ok((_, signaled)) => {
            if signaled && let Some(kernel) = ctx.kernel {
                kernel.vcpus().kick_all();
            }
            SyscallOutcome::Return(0)
        }
        Err(err) => err.into(),
    }
}
