//! `setuid(2)` — update the calling task's UID credentials per Linux rules.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETUID as SYS_SETUID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETUID as SYS_SETUID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setuid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETUID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETUID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let uid = args.args[0] as u32;
    if uid == u32::MAX {
        return Errno::EINVAL.into();
    }
    let mut creds = ctx.tasks.task_credentials(ctx.owner);
    if creds.euid == 0 {
        creds.ruid = uid;
        creds.euid = uid;
        creds.suid = uid;
        creds.fsuid = uid;
    } else if uid == creds.ruid || uid == creds.suid {
        creds.euid = uid;
        creds.fsuid = uid;
    } else {
        return Errno::EPERM.into();
    }
    ctx.tasks.set_task_credentials(ctx.owner, creds);
    SyscallOutcome::Return(0)
}
