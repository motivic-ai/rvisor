//! `fadvise64(2)` — access-pattern hint; file data lives in memory, so every valid
//! hint is already satisfied.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_FADVISE64 as SYS_FADVISE64_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FADVISE64 as SYS_FADVISE64_X86_64;
use rvisor_kernel_fs::FileKind;

use crate::sys::_fs::{file_info, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fadvise64";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FADVISE64_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FADVISE64_X86_64 as usize);

const POSIX_FADV_NOREUSE: u64 = 5;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let info = tri!(file_info(vfs, ctx.thread, fd_table, fd));
    if info.kind == FileKind::PIPE {
        return Errno::ESPIPE.into();
    }
    if (args.args[2] as i64) < 0 || args.args[3] > POSIX_FADV_NOREUSE {
        return Errno::EINVAL.into();
    }
    SyscallOutcome::Return(0)
}
