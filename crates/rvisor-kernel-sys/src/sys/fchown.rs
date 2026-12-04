//! `fchown(2)` — change owner/group of an open descriptor.

use rvisor_kernel_arch::arm64::syscall::SYS_FCHOWN as SYS_FCHOWN_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FCHOWN as SYS_FCHOWN_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::sys::fchownat::id_arg;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fchown";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FCHOWN_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FCHOWN_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    vfs.fchown(
        ctx.thread,
        fd_table,
        fd,
        id_arg(args.args[1]),
        id_arg(args.args[2]),
    )
    .map(|()| 0)
    .into()
}
