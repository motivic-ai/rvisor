//! `recvmsg(2)` — receive payload into scatter `iovec`s along with source `sockaddr`
//! and ancillary `cmsghdr` (`SCM_RIGHTS`, `SCM_CREDENTIALS`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::syscall::SYS_RECVMSG as SYS_RECVMSG_X86_64;
use rvisor_kernel_fs::{FdTable, PollEvents, Vfs};
use rvisor_kernel_net::abi::{MsgFlags, net_errno};
use rvisor_kernel_net::sockabi::{
    LinuxCmsg, LinuxIovec, LinuxMsgHdr, decode_cmsgs, encode_cmsgs, encode_sockaddr,
    max_rights_for_cmsg_buf,
};
use rvisor_kernel_table::RegisteredThread;

use crate::sys::_sock::{
    ARM64_SYS_RECVMSG, MAX_CMSG_LEN, MAX_RW_COUNT, MAX_SOCK_IO, UIO_MAXIOV, fd_from_arg,
    is_fd_nonblock, require_net, wait_for_fd_readiness,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "recvmsg";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_RECVMSG);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RECVMSG_X86_64 as usize);

fn close_installed_fds(vfs: &Vfs, thread: &RegisteredThread, fd_table: &FdTable, fds: &[i32]) {
    for &rfd in fds {
        if let Ok(fd_u32) = u32::try_from(rfd) {
            let _ = vfs.close(thread, fd_table, fd_u32);
        }
    }
}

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
    let mut mh = match LinuxMsgHdr::decode(&mh_buf) {
        Ok(m) => m,
        Err(err) => return err.into(),
    };
    if mh.msg_iovlen > UIO_MAXIOV as u64 {
        return net_errno::EMSGSIZE.into();
    }

    let iovcnt = mh.msg_iovlen as usize;
    let mut iovs = Vec::with_capacity(iovcnt);
    let mut total_cap = 0u64;
    if iovcnt > 0 {
        let total_iov_bytes = iovcnt * LinuxIovec::WIRE_LEN;
        if mh.msg_iov.checked_add(total_iov_bytes as u64).is_none() {
            return Errno::EFAULT.into();
        }
        let mut raw_iovs = vec![0u8; total_iov_bytes];
        if let Err(err) = ctx.copy_in(mh.msg_iov, &mut raw_iovs) {
            return err.into();
        }
        for chunk in raw_iovs.as_chunks::<{ LinuxIovec::WIRE_LEN }>().0 {
            let iov = match LinuxIovec::decode(chunk) {
                Ok(v) => v,
                Err(err) => return err.into(),
            };
            if iov.iov_len > isize::MAX as u64 {
                return Errno::EINVAL.into();
            }
            let Some(next) = total_cap.checked_add(iov.iov_len) else {
                return Errno::EINVAL.into();
            };
            if next > isize::MAX as u64 {
                return Errno::EINVAL.into();
            }
            total_cap = next;
            iovs.push(iov);
        }
    }

    let buf_len = usize::try_from(total_cap)
        .unwrap_or(MAX_SOCK_IO)
        .min(MAX_RW_COUNT)
        .min(MAX_SOCK_IO);
    let mut buf = vec![0u8; buf_len];

    let cmsg_cap = if mh.msg_control != 0 && mh.msg_controllen > 0 {
        usize::try_from(mh.msg_controllen)
            .unwrap_or(MAX_CMSG_LEN)
            .min(MAX_CMSG_LEN)
    } else {
        0
    };
    let max_rights = max_rights_for_cmsg_buf(cmsg_cap, false);
    let dontwait = flags.contains(MsgFlags::DONTWAIT);

    let out = loop {
        match net.recvmsg(vfs, ctx.thread, fd_table, fd, &mut buf, flags, max_rights) {
            Ok(out) => break out,
            Err(Errno::EAGAIN) => {
                if dontwait {
                    return Errno::EAGAIN.into();
                }
                let nonblock = match is_fd_nonblock(vfs, ctx.thread, fd_table, fd) {
                    Ok(nb) => nb,
                    Err(err) => return err.into(),
                };
                if nonblock {
                    return Errno::EAGAIN.into();
                }
                if let Err(outcome) = wait_for_fd_readiness(ctx, fd, PollEvents::IN) {
                    return outcome;
                }
            }
            Err(err) => return err.into(),
        }
    };

    // Scatter received bytes into guest iovecs.
    let copy_total = out.bytes.min(buf.len());
    let mut copied = 0usize;
    for iov in &iovs {
        if copied >= copy_total {
            break;
        }
        if iov.iov_len == 0 {
            continue;
        }
        let take = usize::try_from(iov.iov_len)
            .unwrap_or(copy_total - copied)
            .min(copy_total - copied);
        if let Err(err) = ctx.copy_out(iov.iov_base, &buf[copied..copied + take]) {
            close_installed_fds(vfs, ctx.thread, fd_table, &out.rights_fds);
            return err.into();
        }
        copied += take;
    }

    // Write optional source address.
    if mh.msg_name != 0 {
        if let Some(ref src) = out.src_addr {
            let (encoded, full_len) = encode_sockaddr(src, mh.msg_namelen as usize);
            if !encoded.is_empty()
                && let Err(err) = ctx.copy_out(mh.msg_name, &encoded)
            {
                close_installed_fds(vfs, ctx.thread, fd_table, &out.rights_fds);
                return err.into();
            }
            mh.msg_namelen = full_len;
        } else {
            mh.msg_namelen = 0;
        }
    }

    // Encode optional ancillary control messages (`SCM_CREDENTIALS` / `SCM_RIGHTS`).
    let mut out_flags = out.flags;
    let cmsgs = out.to_cmsgs();
    let mut kept_rights_count = out.rights_fds.len();
    if cmsg_cap > 0 {
        let (encoded, truncated) = encode_cmsgs(&cmsgs, cmsg_cap);
        if truncated {
            out_flags |= MsgFlags::CTRUNC;
            // Close any installed `SCM_RIGHTS` FDs that did not fit in `msg_control`.
            let emitted_rights: usize = decode_cmsgs(&encoded)
                .unwrap_or_default()
                .into_iter()
                .map(|c| match c {
                    LinuxCmsg::Rights(fds) => fds.len(),
                    _ => 0,
                })
                .sum();
            if emitted_rights < out.rights_fds.len() {
                close_installed_fds(
                    vfs,
                    ctx.thread,
                    fd_table,
                    &out.rights_fds[emitted_rights..],
                );
                kept_rights_count = emitted_rights;
            }
        }
        if !encoded.is_empty()
            && let Err(err) = ctx.copy_out(mh.msg_control, &encoded)
        {
            close_installed_fds(
                vfs,
                ctx.thread,
                fd_table,
                &out.rights_fds[..kept_rights_count],
            );
            return err.into();
        }
        mh.msg_controllen = encoded.len() as u64;
    } else {
        if !cmsgs.is_empty() {
            out_flags |= MsgFlags::CTRUNC;
            close_installed_fds(vfs, ctx.thread, fd_table, &out.rights_fds);
            kept_rights_count = 0;
        }
        mh.msg_controllen = 0;
    }

    mh.msg_flags = out_flags.bits();
    if let Err(err) = ctx.copy_out(msg_ptr, &mh.encode()) {
        close_installed_fds(
            vfs,
            ctx.thread,
            fd_table,
            &out.rights_fds[..kept_rights_count],
        );
        return err.into();
    }

    SyscallOutcome::Return(out.bytes as u64)
}
