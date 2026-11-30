//! `recvmmsg(2)` — receive multiple messages on a socket in one syscall.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{WaitEntry, WaitQueue};
use rvisor_kernel_fs::{FileKind, PollEvents};
use rvisor_kernel_net::abi::{MsgFlags, net_errno};
use rvisor_kernel_net::sockabi::LinuxMsgHdr;
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::{ClockId, Deadline, WaitKind, WaitResult, WakeKind, timespec_to_nanos};

use crate::sys::_fs::{file_info, tri};
use crate::sys::_sock::{fd_from_arg, is_fd_nonblock, require_net};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "recvmmsg";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(243);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(299);

/// Size of 64-bit Linux `struct mmsghdr` (`struct msghdr` (56 B) + `u32 msg_len` + 4 B pad).
const MMSGHDR_WIRE_LEN: usize = 64;
const MSG_LEN_OFFSET: u64 = LinuxMsgHdr::WIRE_LEN as u64;
/// Linux `MSG_WAITFORONE`: turn on `MSG_DONTWAIT` after the first message is received.
const MSG_WAITFORONE: u32 = 0x10000;

#[inline]
fn is_socket_kind(kind: FileKind) -> bool {
    matches!(
        kind,
        FileKind::UNIX_SOCKET | FileKind::INET_SOCKET | FileKind::NETLINK_SOCKET
    )
}

#[inline]
fn host_err_to_errno(err: HostError) -> Errno {
    match err {
        HostError::OutOfMemory => Errno::ENOMEM,
        HostError::InvalidArgument => Errno::EINVAL,
        HostError::NotFound => Errno::ENOENT,
        HostError::Unsupported => Errno::ENOSYS,
        HostError::Io(raw) if raw > 0 => Errno(raw),
        HostError::Io(_) => Errno::EIO,
    }
}

/// Receive one message via `recvmsg::handle`, honouring an optional monotonic `deadline`.
fn recv_one_with_deadline(
    ctx: &mut SyscallCtx<'_>,
    fd: u32,
    entry_ptr: u64,
    msg_flags: u32,
    deadline: Option<Deadline>,
) -> SyscallOutcome {
    let Some(deadline) = deadline else {
        let recv_args = SyscallArgs {
            args: [u64::from(fd), entry_ptr, u64::from(msg_flags), 0, 0, 0],
        };
        return crate::sys::recvmsg::handle(ctx, &recv_args);
    };

    let dontwait_flags = msg_flags | MsgFlags::DONTWAIT.bits();
    let nonblock_args = SyscallArgs {
        args: [u64::from(fd), entry_ptr, u64::from(dontwait_flags), 0, 0, 0],
    };

    // Fast path: attempt a non-blocking receive first.
    match crate::sys::recvmsg::handle(ctx, &nonblock_args) {
        SyscallOutcome::Error(Errno::EAGAIN) => {}
        other => return other,
    }

    let caller_dontwait = (msg_flags & MsgFlags::DONTWAIT.bits()) != 0;
    if caller_dontwait || ctx.tasks.clock_rebase().remaining_nanos(deadline) == 0 {
        return Errno::EAGAIN.into();
    }

    let (vfs, fd_table, _net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    match is_fd_nonblock(vfs, ctx.thread, fd_table, fd) {
        Ok(true) => return Errno::EAGAIN.into(),
        Ok(false) => {}
        Err(err) => return err.into(),
    }

    let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
        Ok(p) => p,
        Err(err) => return err.into(),
    };
    let file_h = pinned.handle();
    let queues =
        match vfs.with_pinned_file_ops(ctx.thread, file_h, |ops, fctx| Ok(ops.wait_queues(fctx))) {
            Ok(q) => q,
            Err(err) => {
                vfs.unpin_file(ctx.thread, pinned);
                return err.into();
            }
        };
    if queues.is_empty() {
        vfs.unpin_file(ctx.thread, pinned);
        return Errno::EAGAIN.into();
    }

    let ready_mask =
        PollEvents::IN | PollEvents::ERR | PollEvents::HUP | PollEvents::NVAL | PollEvents::RDHUP;
    let task = ctx.owner.handle();
    let mut attached: Vec<(Handle<WaitQueue>, Handle<WaitEntry>)> = Vec::with_capacity(queues.len());
    for q in queues {
        match ctx.tasks.wait_table().attach(
            q,
            WakeKind::Task { task },
            ready_mask.bits(),
            0,
            ctx.thread,
        ) {
            Ok(entry) => attached.push((q, entry)),
            Err(err) => {
                for (aq, ae) in attached.drain(..) {
                    let _ = ctx.tasks.wait_table().detach(aq, ae, ctx.thread);
                }
                vfs.unpin_file(ctx.thread, pinned);
                return host_err_to_errno(err).into();
            }
        }
    }

    let outcome = loop {
        let ticket = ctx.tasks.prepare_wait(task);
        match crate::sys::recvmsg::handle(ctx, &nonblock_args) {
            SyscallOutcome::Error(Errno::EAGAIN) => {}
            other => break other,
        }
        if is_fd_nonblock(vfs, ctx.thread, fd_table, fd).unwrap_or(true) {
            break Errno::EAGAIN.into();
        }
        match ctx.tasks.wait_with_ticket(
            ctx.owner,
            ctx.thread,
            ticket,
            WaitKind::Interruptible,
            Some(deadline),
        ) {
            WaitResult::Woken => continue,
            WaitResult::TimedOut => break Errno::EAGAIN.into(),
            WaitResult::InterruptedBySignal => break SyscallOutcome::Restart(RestartKind::Sys),
            WaitResult::InterruptedByStop => {
                break SyscallOutcome::Restart(RestartKind::StopTheWorld);
            }
        }
    };

    for (aq, ae) in attached {
        let _ = ctx.tasks.wait_table().detach(aq, ae, ctx.thread);
    }
    vfs.unpin_file(ctx.thread, pinned);
    outcome
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, _net) = tri!(require_net(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let msgvec = args.args[1];
    let vlen = (args.args[2] as u32) as usize;
    let flags = args.args[3] as u32;
    let timeout_ptr = args.args[4];

    // Validate timeout first if provided.
    let deadline = if timeout_ptr != 0 {
        let ts = tri!(ctx.read_timespec(timeout_ptr));
        let ns = tri!(timespec_to_nanos(ts));
        if ns == 0 {
            Some(Deadline::new(ClockId::Monotonic, 0))
        } else {
            Some(
                ctx.tasks
                    .clock_rebase()
                    .deadline_after(ClockId::Monotonic, ns),
            )
        }
    } else {
        None
    };

    // Validate the descriptor so `vlen == 0` still reports `EBADF` / `ENOTSOCK`.
    let info = tri!(file_info(vfs, ctx.thread, fd_table, fd));
    if !is_socket_kind(info.kind) {
        return net_errno::ENOTSOCK.into();
    }

    if vlen == 0 {
        return SyscallOutcome::Return(0);
    }

    let base_flags = flags & !MSG_WAITFORONE;
    let wait_for_one = (flags & MSG_WAITFORONE) != 0;
    let mut received = 0usize;
    let mut final_outcome: Option<SyscallOutcome> = None;

    for i in 0..vlen {
        let Some(entry_ptr) = (i as u64)
            .checked_mul(MMSGHDR_WIRE_LEN as u64)
            .and_then(|off| msgvec.checked_add(off))
        else {
            final_outcome = Some(Errno::EFAULT.into());
            break;
        };

        if received > 0
            && let Some(dl) = deadline
            && ctx.tasks.clock_rebase().remaining_nanos(dl) == 0
        {
            break;
        }

        let mut msg_flags = base_flags;
        if received > 0 && wait_for_one {
            msg_flags |= MsgFlags::DONTWAIT.bits();
        }

        match recv_one_with_deadline(ctx, fd, entry_ptr, msg_flags, deadline) {
            SyscallOutcome::Return(n) => {
                let len_bytes = (n as u32).to_le_bytes();
                let Some(len_ptr) = entry_ptr.checked_add(MSG_LEN_OFFSET) else {
                    final_outcome = Some(Errno::EFAULT.into());
                    break;
                };
                if let Err(err) = ctx.copy_out(len_ptr, &len_bytes) {
                    final_outcome = Some(err.into());
                    break;
                }
                received += 1;
            }
            outcome => {
                final_outcome = Some(outcome);
                break;
            }
        }
    }

    // Update remaining timeout in guest memory before returning, matching Linux `recvmmsg`.
    if timeout_ptr != 0
        && let Some(dl) = deadline
    {
        let rem = ctx.tasks.clock_rebase().remaining_timespec(dl);
        if let Err(err) = ctx.write_timespec(timeout_ptr, rem)
            && received == 0
        {
            return err.into();
        }
    }

    if received > 0 {
        SyscallOutcome::Return(received as u64)
    } else {
        final_outcome.unwrap_or(SyscallOutcome::Return(0))
    }
}
