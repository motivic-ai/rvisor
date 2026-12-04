//! `setgid(2)` — update the calling task's GID credentials per Linux rules.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETGID as SYS_SETGID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETGID as SYS_SETGID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setgid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETGID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETGID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let gid = args.args[0] as u32;
    if gid == u32::MAX {
        return Errno::EINVAL.into();
    }
    let mut creds = ctx.tasks.task_credentials(ctx.owner);
    if creds.euid == 0 {
        creds.rgid = gid;
        creds.egid = gid;
        creds.sgid = gid;
        creds.fsgid = gid;
    } else if gid == creds.rgid || gid == creds.sgid {
        creds.egid = gid;
        creds.fsgid = gid;
    } else {
        return Errno::EPERM.into();
    }
    ctx.tasks.set_task_credentials(ctx.owner, creds);
    SyscallOutcome::Return(0)
}
