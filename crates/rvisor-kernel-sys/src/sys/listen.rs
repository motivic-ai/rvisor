//! `listen(2)` — mark a connection-oriented socket as passive (listening).

use rvisor_kernel_arch::arm64::syscall::SYS_LISTEN as SYS_LISTEN_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_LISTEN as SYS_LISTEN_X86_64;

use crate::sys::_sock::{caller_creds, fd_from_arg, require_net};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "listen";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_LISTEN_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_LISTEN_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let backlog = args.args[1] as i32;
    let creds = caller_creds(ctx);

    match net.listen_with_creds(vfs, ctx.thread, fd_table, fd, backlog, creds) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
