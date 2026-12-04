//! `setgroups(2)` — replace the calling task's supplementary group IDs.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETGROUPS as SYS_SETGROUPS_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETGROUPS as SYS_SETGROUPS_X86_64;
use rvisor_kernel_task::NGROUPS_MAX;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setgroups";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETGROUPS_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETGROUPS_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let creds = ctx.tasks.task_credentials(ctx.owner);
    if creds.euid != 0 {
        return Errno::EPERM.into();
    }
    let n = args.args[0] as i32 as i64;
    if !(0..=NGROUPS_MAX as i64).contains(&n) {
        return Errno::EINVAL.into();
    }
    if n == 0 {
        ctx.tasks.set_task_groups(ctx.owner, Vec::new());
        return SyscallOutcome::Return(0);
    }
    let mut list = vec![0u8; n as usize * 4];
    if let Err(err) = ctx.copy_in(args.args[1], &mut list) {
        return err.into();
    }
    let groups: Vec<u32> = list
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&chunk| u32::from_le_bytes(chunk))
        .collect();
    ctx.tasks.set_task_groups(ctx.owner, groups);
    SyscallOutcome::Return(0)
}
