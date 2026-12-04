//! `setresgid(2)` — set real, effective, and saved-set GIDs per Linux rules.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETRESGID as SYS_SETRESGID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETRESGID as SYS_SETRESGID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setresgid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETRESGID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETRESGID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let rgid = args.args[0] as u32;
    let egid = args.args[1] as u32;
    let sgid = args.args[2] as u32;

    let mut creds = ctx.tasks.task_credentials(ctx.owner);
    if creds.euid != 0 {
        let allowed = [creds.rgid, creds.egid, creds.sgid];
        for id in [rgid, egid, sgid] {
            if id != u32::MAX && !allowed.contains(&id) {
                return Errno::EPERM.into();
            }
        }
    }
    if rgid != u32::MAX {
        creds.rgid = rgid;
    }
    if egid != u32::MAX {
        creds.egid = egid;
    }
    if sgid != u32::MAX {
        creds.sgid = sgid;
    }
    creds.fsgid = creds.egid;
    ctx.tasks.set_task_credentials(ctx.owner, creds);
    SyscallOutcome::Return(0)
}
