//! `gettid(2)` — return the calling task's thread ID (TID).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETTID as SYS_GETTID_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETTID as SYS_GETTID_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "gettid";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETTID_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETTID_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    match ctx.tasks.task_meta(ctx.thread, ctx.owner.handle()) {
        Some(meta) => SyscallOutcome::Return(u64::from(meta.tid)),
        None => SyscallOutcome::Error(Errno::ESRCH),
    }
}
