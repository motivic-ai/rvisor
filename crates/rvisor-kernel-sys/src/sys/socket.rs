//! `socket(2)` — create a network or Unix-domain socket via `rvisor-kernel-net`.

use rvisor_kernel_arch::arm64::syscall::SYS_SOCKET as SYS_SOCKET_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SOCKET as SYS_SOCKET_X86_64;

use crate::sys::_sock::{caller_creds, require_net};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "socket";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SOCKET_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SOCKET_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let domain = args.args[0] as i32;
    let sock_type = args.args[1] as i32;
    let protocol = args.args[2] as i32;
    let creds = caller_creds(ctx);

    match net.socket_with_creds(
        vfs, ctx.thread, fd_table, domain, sock_type, protocol, creds,
    ) {
        Ok(fd) => SyscallOutcome::Return(u64::from(fd)),
        Err(err) => err.into(),
    }
}
