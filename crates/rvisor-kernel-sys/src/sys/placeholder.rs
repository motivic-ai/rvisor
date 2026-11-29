//! Step-0 placeholder syscall proving build-time directory registration works.
//!
//! Adding any new `.rs` file in `src/sys/` exporting `SYSCALL_NAME`,
//! `SYSCALL_NR_ARM64`, `SYSCALL_NR_X86_64`, and `handle` automatically
//! registers it in `SYSCALL_TABLE_ARM64`, `SYSCALL_TABLE_X86_64`,
//! `SYSCALL_TABLE`, and `REGISTERED_SYSCALLS` without editing any shared file.
//! Claiming a syscall number already claimed by another file on either
//! architecture fails compilation on every host.

use crate::{PLACEHOLDER_SYSCALL_NR, SyscallArgs, SyscallCtx, SyscallOutcome};
use rvisor_kernel_abi::errno::Errno;

pub const SYSCALL_NAME: &str = "placeholder";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(PLACEHOLDER_SYSCALL_NR);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(PLACEHOLDER_SYSCALL_NR);

pub fn handle(_ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    if args.args[0] == 0 {
        SyscallOutcome::Error(Errno::ENOSYS)
    } else {
        SyscallOutcome::Return(args.args[0])
    }
}
