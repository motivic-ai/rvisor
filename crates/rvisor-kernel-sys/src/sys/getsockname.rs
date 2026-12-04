//! `getsockname(2)` — return the local address bound to a socket descriptor.

use rvisor_kernel_arch::arm64::syscall::SYS_GETSOCKNAME as SYS_GETSOCKNAME_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETSOCKNAME as SYS_GETSOCKNAME_X86_64;

use crate::sys::_sock::{fd_from_arg, require_net};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getsockname";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETSOCKNAME_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETSOCKNAME_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let addr_ptr = args.args[1];
    let addrlen_ptr = args.args[2];

    let addr = match net.getsockname(vfs, ctx.thread, fd_table, fd) {
        Ok(a) => a,
        Err(err) => return err.into(),
    };
    match ctx.write_sockaddr(addr_ptr, addrlen_ptr, &addr) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
