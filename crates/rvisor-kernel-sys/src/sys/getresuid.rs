//! `getresuid(2)` — read the calling task's real, effective, and saved-set UIDs.
use rvisor_kernel_arch::arm64::syscall::SYS_GETRESUID as SYS_GETRESUID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETRESUID as SYS_GETRESUID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getresuid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETRESUID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETRESUID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let creds = ctx.tasks.task_credentials(ctx.owner);
    let ids = [creds.ruid, creds.euid, creds.suid];
    for (&ptr, id) in args.args[..3].iter().zip(ids) {
        if let Err(err) = ctx.write_u32(ptr, id) {
            return err.into();
        }
    }
    SyscallOutcome::Return(0)
}
