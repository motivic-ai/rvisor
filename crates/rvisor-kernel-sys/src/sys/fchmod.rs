//! `fchmod(2)` — change permission bits of an open descriptor.

use rvisor_kernel_arch::arm64::syscall::SYS_FCHMOD as SYS_FCHMOD_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FCHMOD as SYS_FCHMOD_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fchmod";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FCHMOD_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FCHMOD_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    vfs.fchmod(ctx.thread, fd_table, fd, args.args[1] as u32)
        .map(|()| 0)
        .into()
}
