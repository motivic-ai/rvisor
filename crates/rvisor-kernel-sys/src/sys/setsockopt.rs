//! `setsockopt(2)` — configure a socket option via `rvisor-kernel-net`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SETSOCKOPT as SYS_SETSOCKOPT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SETSOCKOPT as SYS_SETSOCKOPT_X86_64;

use crate::sys::_sock::{MAX_SOCKOPT_LEN, fd_from_arg, require_net, socklen_from_arg};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setsockopt";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SETSOCKOPT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SETSOCKOPT_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let level = args.args[1] as i32;
    let optname = args.args[2] as i32;
    let optval_ptr = args.args[3];
    let optlen = match socklen_from_arg(args.args[4]) {
        Ok(l) => l as usize,
        Err(err) => return err.into(),
    };
    if optlen > MAX_SOCKOPT_LEN {
        return Errno::EINVAL.into();
    }

    let mut val = vec![0u8; optlen];
    if optlen > 0
        && let Err(err) = ctx.copy_in(optval_ptr, &mut val)
    {
        return err.into();
    }

    match net.setsockopt(vfs, ctx.thread, fd_table, fd, level, optname, &val) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
