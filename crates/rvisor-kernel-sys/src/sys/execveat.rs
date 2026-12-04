//! `execveat(2)` — `execve` of a path relative to a descriptor, or of the descriptor itself.

use rvisor_kernel_arch::arm64::syscall::SYS_EXECVEAT as SYS_EXECVEAT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_EXECVEAT as SYS_EXECVEAT_X86_64;

use crate::process::{ExecTarget, do_execveat};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "execveat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EXECVEAT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EXECVEAT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [dirfd, path_ptr, argv_ptr, envp_ptr, flags, _] = args.args;
    let target = ExecTarget {
        dirfd: dirfd as i32,
        path_ptr,
        flags: flags as u32,
    };
    do_execveat(ctx, target, argv_ptr, envp_ptr)
}
