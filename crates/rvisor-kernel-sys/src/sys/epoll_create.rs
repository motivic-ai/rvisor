//! `epoll_create(2)` — legacy x86-64 `epoll` creation delegating to `epoll_create1(0)`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::syscall::SYS_EPOLL_CREATE as SYS_EPOLL_CREATE_X86_64;

use crate::sys::_sock::require_vfs;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "epoll_create";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EPOLL_CREATE_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    if (args.args[0] as i32) <= 0 {
        return Errno::EINVAL.into();
    }

    match vfs.epoll_create1(ctx.thread, fd_table, 0) {
        Ok(fd) => SyscallOutcome::Return(u64::from(fd)),
        Err(err) => err.into(),
    }
}
