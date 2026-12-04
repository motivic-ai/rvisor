//! `exit(2)` — terminate the calling task.
//!
//! `clear_child_tid` (write 0 + futex wake) and the robust list are processed
//! by the task's exit path once the run loop returns.

use rvisor_kernel_arch::arm64::syscall::SYS_EXIT;
use rvisor_kernel_arch::x86_64::syscall::SYS_EXIT as SYS_EXIT_X86_64;

use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "exit";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EXIT as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EXIT_X86_64 as usize);

pub fn handle(_ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    SyscallOutcome::ExitTask((args.args[0] as i32) & 0xFF)
}
