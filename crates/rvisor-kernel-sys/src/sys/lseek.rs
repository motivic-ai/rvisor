//! `lseek(2)` — reposition a file offset (`ESPIPE` on pipes and sockets).

use rvisor_kernel_arch::arm64::syscall::SYS_LSEEK as SYS_LSEEK_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_LSEEK as SYS_LSEEK_X86_64;
use rvisor_kernel_fs::SeekFrom;

use crate::sys::_fs::tri;
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "lseek";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_LSEEK_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_LSEEK_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let whence = tri!(SeekFrom::from_raw(args.args[2] as i32, args.args[1] as i64));
    vfs.lseek(ctx.thread, fd_table, fd, whence).into()
}
