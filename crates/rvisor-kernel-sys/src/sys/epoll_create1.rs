//! `epoll_create1(2)` — create an `epoll` instance descriptor via `rvisor-kernel-fs`.

use rvisor_kernel_arch::arm64::syscall::SYS_EPOLL_CREATE1 as SYS_EPOLL_CREATE1_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_EPOLL_CREATE1 as SYS_EPOLL_CREATE1_X86_64;

use crate::sys::_sock::require_vfs;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "epoll_create1";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EPOLL_CREATE1_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EPOLL_CREATE1_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let flags = args.args[0] as u32;

    match vfs.epoll_create1(ctx.thread, fd_table, flags) {
        Ok(fd) => SyscallOutcome::Return(u64::from(fd)),
        Err(err) => err.into(),
    }
}
