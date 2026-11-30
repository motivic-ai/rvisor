//! Terminal `ioctl`s on PTY ends: termios, window size, and the controlling
//! terminal, session and foreground process group (Linux `tty_jobctrl.c`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGTTOU;
use rvisor_kernel_fs::{
    FdTable, O_NOCTTY, OpenFlags, PTY_MODEM_BITS, PtyIoctl, PtyIoctlResult, TCFLSH, TCGETS,
    TCGETS2, TCSBRK, TCSBRKP, TCSETS, TCSETS2, TCSETSF, TCSETSF2, TCSETSW, TCSETSW2, TCXONC,
    TIOCEXCL, TIOCGETD, TIOCGPGRP, TIOCGPKT, TIOCGPTLCK, TIOCGPTN, TIOCGPTPEER, TIOCGSID,
    TIOCGWINSZ, TIOCMGET, TIOCNOTTY, TIOCNXCL, TIOCOUTQ, TIOCPKT, TIOCSCTTY, TIOCSPGRP, TIOCSPTLCK,
    TIOCSTI, TIOCSWINSZ, TIOCVHANGUP, Termios, Vfs, Winsize,
};
use rvisor_kernel_task::CAP_SYS_ADMIN;

use crate::{RestartKind, SyscallCtx, SyscallOutcome};

/// `B38400`, the speed reported in `struct termios2`.
const SPEED: u32 = 38400;

pub(crate) const fn is_tty_ioctl(cmd: u64) -> bool {
    matches!(
        cmd,
        TCGETS
            | TCSETS
            | TCSETSW
            | TCSETSF
            | TCGETS2
            | TCSETS2
            | TCSETSW2
            | TCSETSF2
            | TCSBRK
            | TCSBRKP
            | TCXONC
            | TCFLSH
            | TIOCEXCL
            | TIOCNXCL
            | TIOCSCTTY
            | TIOCGPGRP
            | TIOCSPGRP
            | TIOCOUTQ
            | TIOCSTI
            | TIOCGWINSZ
            | TIOCSWINSZ
            | TIOCMGET
            | TIOCNOTTY
            | TIOCPKT
            | TIOCGPKT
            | TIOCGETD
            | TIOCGSID
            | TIOCGPTN
            | TIOCSPTLCK
            | TIOCVHANGUP
            | TIOCGPTLCK
            | TIOCGPTPEER
    )
}

pub(crate) fn tty_ioctl(
    ctx: &mut SyscallCtx<'_>,
    vfs: &Vfs,
    fd_table: &FdTable,
    fd: u32,
    cmd: u64,
    arg: u64,
) -> SyscallOutcome {
    match ioctl(ctx, vfs, fd_table, fd, cmd, arg) {
        Ok(v) => SyscallOutcome::Return(v),
        Err(Errno::EINTR) => SyscallOutcome::Restart(RestartKind::Sys),
        Err(err) => err.into(),
    }
}

fn ioctl(
    ctx: &mut SyscallCtx<'_>,
    vfs: &Vfs,
    fd_table: &FdTable,
    fd: u32,
    cmd: u64,
    arg: u64,
) -> Result<u64, Errno> {
    let (pty, is_master) = vfs.pty_of_fd(ctx.thread, fd_table, fd)?;
    let ptys = vfs.pty_registry();
    let typed = |ctx: &SyscallCtx<'_>, req| vfs.pty_ioctl(ctx.thread, fd_table, fd, req);
    // A background process changing the terminal gets `SIGTTOU`.
    let check_change =
        |ctx: &SyscallCtx<'_>| ptys.check_job_control(pty, SIGTTOU, ctx.owner, ctx.thread);
    let is_ctty = |ctx: &SyscallCtx<'_>| {
        ctx.fs_ctx
            .and_then(|fc| vfs.controlling_tty(fc).ok().flatten())
            == Some(pty)
    };
    let ids = |ctx: &SyscallCtx<'_>| {
        let tgid = crate::sys::_task::self_tgid(ctx);
        let (pgid, sid) = ctx
            .tasks
            .thread_group_pgid_sid(ctx.thread_group)
            .unwrap_or((tgid, tgid));
        (tgid, pgid, sid)
    };

    match cmd {
        TCGETS | TCGETS2 => {
            let PtyIoctlResult::Termios(t) = typed(ctx, PtyIoctl::TcGets)? else {
                return Err(Errno::EIO);
            };
            ctx.copy_out(arg, &t.to_linux_bytes())?;
            if cmd == TCGETS2 {
                let speed = [SPEED.to_le_bytes(), SPEED.to_le_bytes()].concat();
                ctx.copy_out(arg + 36, &speed)?;
            }
            Ok(0)
        }
        TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
            check_change(ctx)?;
            let mut raw = [0u8; 36];
            ctx.copy_in(arg, &mut raw)?;
            let t = Termios::from_linux_bytes(&raw);
            let req = match cmd {
                TCSETS | TCSETS2 => PtyIoctl::TcSets(t),
                TCSETSW | TCSETSW2 => PtyIoctl::TcSetsW(t),
                _ => PtyIoctl::TcSetsF(t),
            };
            typed(ctx, req).map(|_| 0)
        }
        TIOCGWINSZ => {
            let PtyIoctlResult::Winsize(ws) = typed(ctx, PtyIoctl::TiocGWinsz)? else {
                return Err(Errno::EIO);
            };
            ctx.copy_out(arg, &ws.to_linux_bytes()).map(|()| 0)
        }
        TIOCSWINSZ => {
            let mut raw = [0u8; 8];
            ctx.copy_in(arg, &mut raw)?;
            let req = PtyIoctl::TiocSWinsz(Winsize::from_linux_bytes(&raw));
            typed(ctx, req).map(|_| 0)
        }
        TCFLSH => {
            check_change(ctx)?;
            typed(ctx, PtyIoctl::TcFlush(arg as u32)).map(|_| 0)
        }
        // Output is never held back: drain, break and flow control have nothing to do.
        TCSBRK | TCSBRKP | TCXONC => check_change(ctx).map(|()| 0),
        TIOCEXCL | TIOCNXCL => Ok(0),
        TIOCGETD => ctx.write_i32(arg, 0).map(|()| 0),
        TIOCOUTQ => {
            let PtyIoctlResult::U32(n) = typed(ctx, PtyIoctl::TiocOutq)? else {
                return Err(Errno::EIO);
            };
            ctx.write_i32(arg, n.min(i32::MAX as u32) as i32)
                .map(|()| 0)
        }
        TIOCGPTN | TIOCGPTLCK => {
            let req = if cmd == TIOCGPTN {
                PtyIoctl::TiocGPtn
            } else {
                PtyIoctl::TiocGPtlck
            };
            let PtyIoctlResult::U32(n) = typed(ctx, req)? else {
                return Err(Errno::EIO);
            };
            ctx.write_i32(arg, n as i32).map(|()| 0)
        }
        TIOCSPTLCK => {
            let lock = ctx.read_i32(arg)? != 0;
            typed(ctx, PtyIoctl::TiocSPtlck(lock)).map(|_| 0)
        }
        TIOCGPGRP | TIOCGSID => {
            if !is_master && !is_ctty(ctx) {
                return Err(Errno::ENOTTY);
            }
            let (session, fg) = ptys.session(pty).ok_or(Errno::EIO)?;
            let val = if cmd == TIOCGPGRP {
                fg
            } else if session == 0 {
                return Err(Errno::ENOTTY);
            } else {
                session as i32
            };
            ctx.write_i32(arg, val).map(|()| 0)
        }
        TIOCSPGRP => {
            match check_change(ctx) {
                Err(Errno::EIO) => return Err(Errno::ENOTTY),
                other => other?,
            }
            let pgrp = ctx.read_i32(arg)?;
            if pgrp < 0 {
                return Err(Errno::EINVAL);
            }
            let (_, _, sid) = ids(ctx);
            if !is_ctty(ctx) || ptys.session(pty).is_none_or(|(s, _)| s != sid) {
                return Err(Errno::ENOTTY);
            }
            match ctx.tasks.process_group_session(pgrp as u32) {
                None => Err(Errno::ESRCH),
                Some(s) if s != sid => Err(Errno::EPERM),
                Some(_) => typed(ctx, PtyIoctl::TiocSPgrp(pgrp)).map(|_| 0),
            }
        }
        TIOCSCTTY => {
            let fs_ctx = ctx.fs_ctx.ok_or(Errno::ENOTTY)?;
            let (tgid, pgid, sid) = ids(ctx);
            let (session, _) = ptys.session(pty).ok_or(Errno::EIO)?;
            if sid == tgid && session == sid {
                return Ok(0);
            }
            if sid != tgid || vfs.controlling_tty(fs_ctx)?.is_some() {
                return Err(Errno::EPERM);
            }
            // Stealing a controlling terminal from another session requires `arg == 1`
            // and `CAP_SYS_ADMIN` (Linux `tiocsctty`), and clears `ctty` from all
            // processes in the previous session (`session_clear_tty`).
            if session != 0 {
                if arg != 1
                    || !ctx
                        .tasks
                        .caps(ctx.owner.handle())
                        .has_effective(CAP_SYS_ADMIN)
                {
                    return Err(Errno::EPERM);
                }
                vfs.session_clear_tty(session, Some(pty), ctx.thread);
            }
            ptys.set_session(pty, sid, pgid as i32)?;
            vfs.set_controlling_tty(fs_ctx, Some(pty)).map(|()| 0)
        }
        TIOCNOTTY => {
            let fs_ctx = ctx.fs_ctx.ok_or(Errno::ENOTTY)?;
            if is_master || !is_ctty(ctx) {
                return Err(Errno::ENOTTY);
            }
            let (tgid, _, sid) = ids(ctx);
            if sid == tgid {
                ptys.disassociate(pty, false, ctx.thread);
                vfs.session_clear_tty(sid, Some(pty), ctx.thread);
            }
            vfs.set_controlling_tty(fs_ctx, None).map(|()| 0)
        }
        TIOCPKT => {
            let enable = ctx.read_i32(arg)? != 0;
            typed(ctx, PtyIoctl::TiocPkt(enable)).map(|_| 0)
        }
        TIOCGPKT => {
            let PtyIoctlResult::U32(n) = typed(ctx, PtyIoctl::TiocGPkt)? else {
                return Err(Errno::EIO);
            };
            ctx.write_i32(arg, n as i32).map(|()| 0)
        }
        TIOCGPTPEER => {
            if !is_master {
                return Err(Errno::ENOTTY);
            }
            let flags = OpenFlags::from_bits(arg as u32);
            let (new_fd, pty_id) = vfs.open_pty_peer(ctx.thread, fd_table, fd, flags)?;
            if (flags.bits() & O_NOCTTY) == 0
                && let Some(fs_ctx) = ctx.fs_ctx
            {
                let (tgid, pgid, sid) = ids(ctx);
                if sid == tgid
                    && vfs.controlling_tty(fs_ctx).ok().flatten().is_none()
                    && ptys.session(pty_id).is_some_and(|(s, _)| s == 0)
                {
                    let _ = ptys.set_session(pty_id, sid, pgid as i32);
                    let _ = vfs.set_controlling_tty(fs_ctx, Some(pty_id));
                }
            }
            Ok(u64::from(new_fd))
        }
        TIOCSTI => {
            if !is_ctty(ctx)
                && !ctx
                    .tasks
                    .caps(ctx.owner.handle())
                    .has_effective(CAP_SYS_ADMIN)
            {
                return Err(Errno::EPERM);
            }
            let mut byte = [0u8; 1];
            ctx.copy_in(arg, &mut byte)?;
            ptys.inject_input_byte(pty, byte[0], ctx.thread).map(|()| 0)
        }
        TIOCVHANGUP => {
            if !ctx
                .tasks
                .caps(ctx.owner.handle())
                .has_effective(CAP_SYS_ADMIN)
            {
                return Err(Errno::EPERM);
            }
            let old_session = ptys.vhangup(pty, ctx.thread);
            vfs.session_clear_tty(old_session, Some(pty), ctx.thread);
            Ok(0)
        }
        TIOCMGET => ctx.write_i32(arg, PTY_MODEM_BITS).map(|()| 0),
        _ => Err(Errno::ENOTTY),
    }
}
