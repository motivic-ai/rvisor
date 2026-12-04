//! `sendmsg(2)` — gather `iovec` payload and ancillary `cmsghdr` (`SCM_RIGHTS`,
//! `SCM_CREDENTIALS`) and send on a socket.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SENDMSG as SYS_SENDMSG_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SENDMSG as SYS_SENDMSG_X86_64;
use rvisor_kernel_fs::PollEvents;
use rvisor_kernel_net::abi::{MsgFlags, SOCK_STREAM, SOL_SOCKET};
use rvisor_kernel_net::sockabi::{LinuxIovec, LinuxMsgHdr, decode_cmsgs};
use rvisor_kernel_net::vfs_seam::SendMsgControl;

use crate::sys::_sock::{
    MAX_CMSG_LEN, MAX_RW_COUNT, MAX_SOCK_IO, SO_TYPE, UIO_MAXIOV, caller_creds,
    clear_matching_restart_record, fd_from_arg, is_fd_nonblock, queue_sigpipe, require_net,
    retry_fd_blocking,
};
use crate::{RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sendmsg";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SENDMSG_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SENDMSG_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let msg_ptr = args.args[1];
    let flags = MsgFlags::from_bits(args.args[2] as u32);

    let mut mh_buf = [0u8; LinuxMsgHdr::WIRE_LEN];
    if let Err(err) = ctx.copy_in(msg_ptr, &mut mh_buf) {
        return err.into();
    }
    let mh = match LinuxMsgHdr::decode(&mh_buf) {
        Ok(m) => m,
        Err(err) => return err.into(),
    };
    if mh.msg_iovlen > UIO_MAXIOV as u64 {
        return Errno::EMSGSIZE.into();
    }

    let dest = if mh.msg_name != 0 && mh.msg_namelen > 0 {
        match ctx.read_sockaddr(mh.msg_name, mh.msg_namelen) {
            Ok(a) => Some(a),
            Err(err) => return err.into(),
        }
    } else {
        None
    };

    let control = if mh.msg_controllen > 0 {
        let ctrl_len = match usize::try_from(mh.msg_controllen) {
            Ok(l) if l <= MAX_CMSG_LEN => l,
            _ => return Errno::ENOBUFS.into(),
        };
        let mut ctrl_buf = vec![0u8; ctrl_len];
        if let Err(err) = ctx.copy_in(mh.msg_control, &mut ctrl_buf) {
            return err.into();
        }
        let cmsgs = match decode_cmsgs(&ctrl_buf) {
            Ok(c) => c,
            Err(err) => return err.into(),
        };
        match SendMsgControl::from_cmsgs(&cmsgs) {
            Ok(c) => c,
            Err(err) => return err.into(),
        }
    } else {
        SendMsgControl::default()
    };

    let iovcnt = mh.msg_iovlen as usize;
    let mut payload = Vec::new();
    if iovcnt > 0 {
        let total_iov_bytes = iovcnt * LinuxIovec::WIRE_LEN;
        if mh.msg_iov.checked_add(total_iov_bytes as u64).is_none() {
            return Errno::EFAULT.into();
        }
        let mut raw_iovs = vec![0u8; total_iov_bytes];
        if let Err(err) = ctx.copy_in(mh.msg_iov, &mut raw_iovs) {
            return err.into();
        }

        let mut iovs = Vec::with_capacity(iovcnt);
        let mut total_requested = 0u64;
        for chunk in raw_iovs.as_chunks::<{ LinuxIovec::WIRE_LEN }>().0 {
            let iov = match LinuxIovec::decode(chunk) {
                Ok(v) => v,
                Err(err) => return err.into(),
            };
            if iov.iov_len > isize::MAX as u64 {
                return Errno::EINVAL.into();
            }
            let Some(next) = total_requested.checked_add(iov.iov_len) else {
                return Errno::EINVAL.into();
            };
            if next > isize::MAX as u64 {
                return Errno::EINVAL.into();
            }
            total_requested = next;
            iovs.push(iov);
        }

        let cap = usize::try_from(total_requested)
            .unwrap_or(MAX_SOCK_IO)
            .min(MAX_RW_COUNT)
            .min(MAX_SOCK_IO);
        payload.reserve(cap);
        for iov in iovs {
            if iov.iov_len == 0 {
                continue;
            }
            let rem = cap.saturating_sub(payload.len());
            if rem == 0 {
                break;
            }
            let take = usize::try_from(iov.iov_len).unwrap_or(rem).min(rem);
            let start = payload.len();
            payload.resize(start + take, 0);
            if let Err(err) = ctx.copy_in(iov.iov_base, &mut payload[start..]) {
                return err.into();
            }
        }
    }

    let creds = caller_creds(ctx);
    let dontwait = flags.contains(MsgFlags::DONTWAIT);

    let mut sent = match retry_fd_blocking(ctx, fd, PollEvents::OUT, dontwait, |ctx| {
        net.sendmsg(
            vfs,
            ctx.thread,
            fd_table,
            fd,
            &payload,
            dest.as_ref(),
            &control,
            flags,
            creds,
        )
    }) {
        Ok(n) => n,
        Err(SyscallOutcome::Error(Errno::EPIPE)) => {
            if !flags.contains(MsgFlags::NOSIGNAL) {
                queue_sigpipe(ctx);
            }
            return Errno::EPIPE.into();
        }
        Err(outcome) => return outcome,
    };

    // On a blocking `SOCK_STREAM` socket (without `MSG_DONTWAIT` or `O_NONBLOCK`),
    // loop until all payload bytes are transmitted, clearing any already-delivered
    // `SCM_RIGHTS` / control data after the first chunk so rights are passed only once.
    // `SOCK_DGRAM` and `SOCK_SEQPACKET` remain atomic single-message sends.
    if sent > 0 && sent < payload.len() && !dontwait {
        let nonblock = is_fd_nonblock(vfs, ctx.thread, fd_table, fd).unwrap_or(true);
        let is_stream = if !nonblock {
            let mut ty_buf = [0u8; 4];
            net.getsockopt(
                vfs,
                ctx.thread,
                fd_table,
                fd,
                SOL_SOCKET,
                SO_TYPE,
                &mut ty_buf,
            )
            .ok()
            .filter(|&n| n >= 4)
            .is_some_and(|_| i32::from_ne_bytes(ty_buf) == SOCK_STREAM)
        } else {
            false
        };
        if is_stream {
            let empty_control = SendMsgControl::default();
            while sent < payload.len() {
                match retry_fd_blocking(ctx, fd, PollEvents::OUT, false, |ctx| {
                    net.sendmsg(
                        vfs,
                        ctx.thread,
                        fd_table,
                        fd,
                        &payload[sent..],
                        dest.as_ref(),
                        &empty_control,
                        flags,
                        creds,
                    )
                }) {
                    Ok(0) => break,
                    Ok(n) => sent += n,
                    // Once `sent > 0` bytes have been transmitted, return the partial
                    // byte count on subsequent `EAGAIN` (timeout), `EINTR` (signal),
                    // `EPIPE`, STW, or other error per Linux `SOCK_STREAM` semantics.
                    // Clear any STW `RestartRecord` armed by `retry_fd_blocking` so it
                    // does not leak past this syscall's return.
                    Err(SyscallOutcome::Restart(RestartKind::StopTheWorld)) => {
                        let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
                        clear_matching_restart_record(ctx, current_pc);
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
    }

    SyscallOutcome::Return(sent as u64)
}
