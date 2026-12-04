//! `shutdown(2)` — shut down read, write, or both halves of a socket.

use rvisor_kernel_arch::arm64::syscall::SYS_SHUTDOWN as SYS_SHUTDOWN_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SHUTDOWN as SYS_SHUTDOWN_X86_64;
use rvisor_kernel_net::abi::ShutdownHow;

use crate::sys::_sock::{fd_from_arg, require_net};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "shutdown";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SHUTDOWN_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SHUTDOWN_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let how = match ShutdownHow::from_raw(args.args[1] as i32) {
        Ok(h) => h,
        Err(err) => return err.into(),
    };

    match net.shutdown(vfs, ctx.thread, fd_table, fd, how) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
