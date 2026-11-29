//! `connect(2)` — initiate a socket connection (blocking on `EINPROGRESS` for blocking sockets).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::syscall::SYS_CONNECT as SYS_CONNECT_X86_64;
use rvisor_kernel_fs::PollEvents;
use rvisor_kernel_net::abi::{SOL_SOCKET, net_errno};

use crate::sys::_sock::{
    ARM64_SYS_CONNECT, SO_ERROR, caller_creds, fd_from_arg, is_fd_nonblock, require_net,
    socklen_from_arg, wait_for_fd_readiness,
};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "connect";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_CONNECT);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CONNECT_X86_64 as usize);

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
    let creds = caller_creds(ctx);

    match net.connect_with_creds(vfs, ctx.thread, fd_table, fd, &addr, creds) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) if err == net_errno::EINPROGRESS => {
            let nonblock = match is_fd_nonblock(vfs, ctx.thread, fd_table, fd) {
                Ok(nb) => nb,
                Err(e) => return e.into(),
            };
            if nonblock {
                return net_errno::EINPROGRESS.into();
            }
            if let Err(outcome) =
                wait_for_fd_readiness(ctx, fd, PollEvents::OUT | PollEvents::ERR | PollEvents::HUP)
            {
                // Per Linux `connect(2)` / `signal(7)`, a signal interrupting a blocking
                // `connect()` after SYN is sent MUST return `EINTR` rather than restarting
                // (restarting would re-invoke `connect()` on the `SYN_SENT` socket and fail
                // with `EALREADY`). The connection continues asynchronously.
                return match outcome {
                    SyscallOutcome::Restart(RestartKind::Sys) => Errno::EINTR.into(),
                    other => other,
                };
            }
            let mut err_buf = [0u8; 4];
            match net.getsockopt(
                vfs,
                ctx.thread,
                fd_table,
                fd,
                SOL_SOCKET,
                SO_ERROR,
                &mut err_buf,
            ) {
                Ok(n) if n >= 4 => {
                    let so_err = i32::from_le_bytes(err_buf);
                    if so_err == 0 {
                        SyscallOutcome::Return(0)
                    } else {
                        Errno(so_err).into()
                    }
                }
                Ok(_) => SyscallOutcome::Return(0),
                Err(e) => e.into(),
            }
        }
        Err(err) => err.into(),
    }
}
