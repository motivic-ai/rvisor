//! `pipe2(2)` — create a pipe and store `[read_fd, write_fd]` to guest memory.

use rvisor_kernel_arch::arm64::syscall::SYS_PIPE2 as SYS_PIPE2_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_PIPE2 as SYS_PIPE2_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::require_vfs;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "pipe2";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_PIPE2_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_PIPE2_X86_64 as usize);

/// Shared by `pipe2(2)` and x86-64 `pipe(2)`: on a bad `fds_ptr` both ends are closed (`EFAULT`).
pub(crate) fn pipe_impl(ctx: &mut SyscallCtx<'_>, fds_ptr: u64, flags: u32) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let (rfd, wfd) = tri!(vfs.create_pipe(ctx.thread, fd_table, flags));
    let mut buf = [0u8; 8];
    buf[..4].copy_from_slice(&rfd.to_le_bytes());
    buf[4..].copy_from_slice(&wfd.to_le_bytes());
    if let Err(err) = ctx.copy_out(fds_ptr, &buf) {
        let _ = vfs.close(ctx.thread, fd_table, rfd);
        let _ = vfs.close(ctx.thread, fd_table, wfd);
        return err.into();
    }
    SyscallOutcome::Return(0)
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    pipe_impl(ctx, args.args[0], args.args[1] as u32)
}
