//! `flock(2)` — whole-file advisory locks owned by the open file description,
//! independent of `fcntl` record locks.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::syscall::SYS_FLOCK as SYS_FLOCK_X86_64;

use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

/// `include/uapi/asm-generic/unistd.h` (not yet in `rvisor_kernel_arch::arm64::syscall`).
const SYS_FLOCK_ARM64: usize = 32;

pub const SYSCALL_NAME: &str = "flock";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FLOCK_ARM64);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FLOCK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    // A bad fd fails after the operation is validated, as on Linux.
    let fd = fd_from_arg(args.args[0]).unwrap_or(u32::MAX);
    match vfs.flock(fd_table, fd, args.args[1] as u32, ctx.owner, ctx.thread) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(Errno::EINTR) => RestartKind::Sys.into(),
        Err(Errno::ERESTARTNOINTR) => RestartKind::StopTheWorld.into(),
        Err(err) => err.into(),
    }
}
