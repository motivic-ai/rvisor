//! `getpgrp(2)` (x86-64 only) — the caller's process group ID.
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETPGRP as SYS_GETPGRP_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getpgrp";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETPGRP_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    match ctx.tasks.thread_group_pgid_sid(ctx.thread_group) {
        Some((pgid, _)) => SyscallOutcome::Return(u64::from(pgid)),
        None => Errno::ESRCH.into(),
    }
}
