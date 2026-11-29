//! `fork(2)` (x86-64 only) — `clone(SIGCHLD)`.

use rvisor_kernel_abi::signal::SIGCHLD;
use rvisor_kernel_arch::x86_64::syscall::SYS_FORK;

use crate::process::{CloneArgs, do_clone};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fork";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FORK as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    do_clone(ctx, CloneArgs::from_clone(SIGCHLD as u64, 0, 0, 0, 0))
}
