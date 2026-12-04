//! `get_robust_list(2)` — read a task's robust futex list head and length.
//!
//! Reads the caller's own list (`pid == 0` or caller's TID) or another live
//! task's list when permitted by Linux's `ptrace_may_access(PTRACE_MODE_READ_REALCREDS)`
//! rule (same thread group, `CAP_SYS_PTRACE`, or dumpable same-UID task).
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GET_ROBUST_LIST as SYS_GET_ROBUST_LIST_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GET_ROBUST_LIST as SYS_GET_ROBUST_LIST_X86_64;

use crate::sys::_task::self_tid;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "get_robust_list";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GET_ROBUST_LIST_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GET_ROBUST_LIST_X86_64 as usize);

const CAP_SYS_PTRACE: u32 = 19;
const SUID_DUMP_USER: u32 = 1;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let pid = args.args[0] as i32;
    let head_ptr = args.args[1];
    let len_ptr = args.args[2];
    if pid < 0 {
        return Errno::ESRCH.into();
    }
    let (head, len) = if pid == 0 || pid as u32 == self_tid(ctx) {
        ctx.tasks.get_robust_list(ctx.owner)
    } else {
        let Some(target) = ctx.tasks.find_task_by_tid(pid as u32) else {
            return Errno::ESRCH.into();
        };
        let Some(target_meta) = ctx.tasks.task_meta(ctx.thread, target) else {
            return Errno::ESRCH.into();
        };
        let same_tg = target_meta.thread_group == ctx.thread_group;
        let has_ptrace = ctx
            .tasks
            .caps(ctx.owner.handle())
            .has_effective(CAP_SYS_PTRACE);
        if !same_tg && !has_ptrace {
            // Linux `ptrace_may_access(PTRACE_MODE_READ_REALCREDS)` requires both
            // `SUID_DUMP_USER` (1) and caller real UID/GID matching all target UID/GIDs.
            let dumpable =
                ctx.tasks.dumpable(target_meta.thread_group).unwrap_or(0) == SUID_DUMP_USER;
            let Some(target_creds) = ctx.tasks.task_credentials_by_handle(ctx.thread, target)
            else {
                return Errno::ESRCH.into();
            };
            let caller = ctx.tasks.task_credentials(ctx.owner);
            let creds_match = caller.ruid == target_creds.euid
                && caller.ruid == target_creds.suid
                && caller.ruid == target_creds.ruid
                && caller.rgid == target_creds.egid
                && caller.rgid == target_creds.sgid
                && caller.rgid == target_creds.rgid;
            if !dumpable || !creds_match {
                return Errno::EPERM.into();
            }
        }
        match ctx.tasks.get_robust_list_for_task(target) {
            Some(pair) => pair,
            None => return Errno::ESRCH.into(),
        }
    };
    if let Err(err) = ctx.copy_out(head_ptr, &head.to_le_bytes()) {
        return err.into();
    }
    match ctx.copy_out(len_ptr, &len.to_le_bytes()) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
