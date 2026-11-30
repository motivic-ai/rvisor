//! `setsid(2)` — start a new session without a controlling terminal; `EPERM` for a
//! process group leader.
use rvisor_kernel_arch::arm64::syscall::SYS_SETSID as SYS_SETSID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETSID as SYS_SETSID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setsid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETSID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETSID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    match ctx.tasks.set_sid(ctx.thread_group) {
        Ok(sid) => {
            if let (Some(vfs), Some(fs_ctx)) = (ctx.vfs, ctx.fs_ctx) {
                let _ = vfs.set_controlling_tty(fs_ctx, None);
            }
            SyscallOutcome::Return(u64::from(sid))
        }
        Err(err) => err.into(),
    }
}
