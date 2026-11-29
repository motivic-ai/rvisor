//! `getpgid(2)` — process group ID of `pid` (`0` = caller).
use rvisor_kernel_abi::errno::Errno;
use crate::sys::_task::target_thread_group;
use rvisor_kernel_arch::arm64::syscall::SYS_GETPGID as SYS_GETPGID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETPGID as SYS_GETPGID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getpgid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETPGID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETPGID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    match target_thread_group(ctx, args.args[0] as i32)
        .and_then(|tg| ctx.tasks.thread_group_pgid_sid(tg).ok_or(Errno::ESRCH))
    {
        Ok((pgid, _)) => SyscallOutcome::Return(u64::from(pgid)),
        Err(err) => err.into(),
    }
}
