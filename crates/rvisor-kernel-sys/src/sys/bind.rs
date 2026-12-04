//! `bind(2)` — bind a socket descriptor to a decoded Linux `sockaddr`.

use rvisor_kernel_arch::arm64::syscall::SYS_BIND as SYS_BIND_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_BIND as SYS_BIND_X86_64;

use crate::sys::_sock::{fd_from_arg, require_net, socklen_from_arg};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "bind";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_BIND_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_BIND_X86_64 as usize);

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
    let addrlen = match socklen_from_arg(args.args[2]) {
        Ok(l) => l,
        Err(err) => return err.into(),
    };
    let addr = match ctx.read_sockaddr(addr_ptr, addrlen) {
        Ok(a) => a,
        Err(err) => return err.into(),
    };

    match net.bind(vfs, ctx.thread, fd_table, fd, &addr) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
