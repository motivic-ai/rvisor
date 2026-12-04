//! `setresuid(2)` — set real, effective, and saved-set UIDs per Linux rules.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETRESUID as SYS_SETRESUID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETRESUID as SYS_SETRESUID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setresuid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETRESUID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETRESUID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let ruid = args.args[0] as u32;
    let euid = args.args[1] as u32;
    let suid = args.args[2] as u32;

    let mut creds = ctx.tasks.task_credentials(ctx.owner);
    if creds.euid != 0 {
        let allowed = [creds.ruid, creds.euid, creds.suid];
        for id in [ruid, euid, suid] {
            if id != u32::MAX && !allowed.contains(&id) {
                return Errno::EPERM.into();
            }
        }
    }
    if ruid != u32::MAX {
        creds.ruid = ruid;
    }
    if euid != u32::MAX {
        creds.euid = euid;
    }
    if suid != u32::MAX {
        creds.suid = suid;
    }
    creds.fsuid = creds.euid;
    ctx.tasks.set_task_credentials(ctx.owner, creds);
    SyscallOutcome::Return(0)
}
