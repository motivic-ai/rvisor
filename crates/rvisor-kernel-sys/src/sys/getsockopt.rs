//! `getsockopt(2)` — query a socket option via `rvisor-kernel-net`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_GETSOCKOPT as SYS_GETSOCKOPT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETSOCKOPT as SYS_GETSOCKOPT_X86_64;

use crate::sys::_sock::{MAX_SOCKOPT_LEN, fd_from_arg, require_net};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getsockopt";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETSOCKOPT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETSOCKOPT_X86_64 as usize);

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
    let optlen_ptr = args.args[4];

    let user_len = match ctx.read_i32(optlen_ptr) {
        Ok(l) if l >= 0 => l as usize,
        Ok(_) => return Errno::EINVAL.into(),
        Err(err) => return err.into(),
    };
    let cap = user_len.min(MAX_SOCKOPT_LEN);
    let mut out = vec![0u8; cap];

    let written = match net.getsockopt(vfs, ctx.thread, fd_table, fd, level, optname, &mut out) {
        Ok(n) => n,
        Err(err) => return err.into(),
    };

    if written > 0
        && let Err(err) = ctx.copy_out(optval_ptr, &out[..written])
    {
        return err.into();
    }
    if let Err(err) = ctx.write_u32(optlen_ptr, written as u32) {
        return err.into();
    }

    SyscallOutcome::Return(0)
}
