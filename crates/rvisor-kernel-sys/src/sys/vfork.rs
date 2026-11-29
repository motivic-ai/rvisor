//! `vfork(2)` (x86-64 only) — `clone(CLONE_VM | CLONE_VFORK | SIGCHLD)`.

use rvisor_kernel_abi::signal::SIGCHLD;
use rvisor_kernel_arch::x86_64::syscall::SYS_VFORK;

use crate::process::{CLONE_VFORK, CLONE_VM, CloneArgs, do_clone};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "vfork";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_VFORK as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, _args: &SyscallArgs) -> SyscallOutcome {
    let flags = CLONE_VM | CLONE_VFORK | SIGCHLD as u64;
    do_clone(ctx, CloneArgs::from_clone(flags, 0, 0, 0, 0))
}
