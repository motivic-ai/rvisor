//! `connect(2)` — initiate a socket connection (blocking on `EINPROGRESS` for blocking sockets).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_CONNECT as SYS_CONNECT_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_CONNECT as SYS_CONNECT_X86_64;
use rvisor_kernel_fs::PollEvents;
use rvisor_kernel_net::abi::SOL_SOCKET;

use crate::signal::restart_record_matches;
use crate::sys::_sock::{
    SO_ERROR, caller_creds, clear_matching_restart_record, fd_from_arg, is_fd_nonblock,
    require_net, socklen_from_arg, wait_for_fd_readiness,
};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "connect";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_CONNECT_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_CONNECT_X86_64 as usize);

/// `RestartRecord::phase` tag indicating a blocking `connect(2)` already sent its
/// SYN (`EINPROGRESS`) and was unwound by transparent stop-the-world while waiting
/// for completion; on resume it MUST wait for readiness + check `SO_ERROR` instead
/// of re-calling `connect_with_creds` (which would fail with `EALREADY`/`EISCONN`).
const CONNECT_RESTART_PHASE_WAIT: u32 = 1;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;

    // Resume an in-progress blocking `connect(2)` after a transparent STW pause
    // without re-reading guest `sockaddr` or re-calling `connect_with_creds`.
    let resumed_fd = {
        let rec = *ctx.tasks.restart_record(ctx.owner);
        if restart_record_matches(&rec, ctx.syscall_nr, current_pc)
            && rec.phase == CONNECT_RESTART_PHASE_WAIT
        {
            Some(rec.args[0] as u32)
        } else {
            None
        }
    };

    let fd = if let Some(saved_fd) = resumed_fd {
        saved_fd
    } else {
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
            Ok(()) => return SyscallOutcome::Return(0),
            Err(err) if err == Errno::EINPROGRESS => {
                let nonblock = match is_fd_nonblock(vfs, ctx.thread, fd_table, fd) {
                    Ok(nb) => nb,
                    Err(e) => return e.into(),
                };
                if nonblock {
                    return Errno::EINPROGRESS.into();
                }
                fd
            }
            Err(err) => return err.into(),
        }
    };

    if let Err(outcome) =
        wait_for_fd_readiness(ctx, fd, PollEvents::OUT | PollEvents::ERR | PollEvents::HUP)
    {
        return match outcome {
            SyscallOutcome::Restart(RestartKind::StopTheWorld) => {
                let rec = ctx.tasks.restart_record_mut(ctx.owner);
                rec.clear();
                rec.arm(
                    ctx.syscall_nr,
                    rvisor_kernel_task::RestartKind::StopTheWorld,
                    CONNECT_RESTART_PHASE_WAIT,
                );
                rec.pinned_aux = current_pc;
                rec.args[0] = u64::from(fd);
                rec.set_bypass_seccomp(true);
                SyscallOutcome::Restart(RestartKind::StopTheWorld)
            }
            // Per Linux `connect(2)` / `signal(7)`, a signal interrupting a blocking
            // `connect()` after SYN is sent MUST return `EINTR` rather than restarting
            // (restarting would re-invoke `connect()` on the `SYN_SENT` socket and fail
            // with `EALREADY`). The connection continues asynchronously.
            SyscallOutcome::Restart(RestartKind::Sys) => {
                clear_matching_restart_record(ctx, current_pc);
                Errno::EINTR.into()
            }
            other => {
                clear_matching_restart_record(ctx, current_pc);
                other
            }
        };
    }

    clear_matching_restart_record(ctx, current_pc);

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
