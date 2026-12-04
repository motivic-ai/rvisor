//! `getgroups(2)` — read the calling task's supplementary group IDs.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETGROUPS as SYS_GETGROUPS_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETGROUPS as SYS_GETGROUPS_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getgroups";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETGROUPS_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETGROUPS_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let size = args.args[0] as i32;
    if size < 0 {
        return Errno::EINVAL.into();
    }
    let groups = ctx.tasks.task_groups(ctx.owner.handle());
    if size == 0 {
        return SyscallOutcome::Return(groups.len() as u64);
    }
    if (size as usize) < groups.len() {
        return Errno::EINVAL.into();
    }
    if !groups.is_empty() {
        let mut buf = Vec::with_capacity(groups.len() * 4);
        for g in &groups {
            buf.extend_from_slice(&g.to_le_bytes());
        }
        if let Err(err) = ctx.copy_out(args.args[1], &buf) {
            return err.into();
        }
    }
    SyscallOutcome::Return(groups.len() as u64)
}
