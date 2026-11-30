//! `execveat(2)` — `execve` of a path relative to a descriptor, or of the descriptor itself.

use crate::process::{ExecTarget, do_execveat};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "execveat";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(281);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(322);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let [dirfd, path_ptr, argv_ptr, envp_ptr, flags, _] = args.args;
    let target = ExecTarget {
        dirfd: dirfd as i32,
        path_ptr,
        flags: flags as u32,
    };
    do_execveat(ctx, target, argv_ptr, envp_ptr)
}
