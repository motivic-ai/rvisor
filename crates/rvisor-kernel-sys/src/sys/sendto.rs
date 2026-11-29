//! `sendto(2)` — send payload bytes on a socket with optional destination `sockaddr`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::syscall::SYS_SENDTO as SYS_SENDTO_X86_64;
use rvisor_kernel_fs::PollEvents;
use rvisor_kernel_net::abi::MsgFlags;

use crate::sys::_sock::{
    ARM64_SYS_SENDTO, MAX_SOCK_IO, caller_creds, fd_from_arg, is_fd_nonblock, require_net,
    socklen_from_arg, wait_for_fd_readiness,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sendto";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_SENDTO);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SENDTO_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, net) = match require_net(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let buf_ptr = args.args[1];
    let len_raw = args.args[2];
    let flags = MsgFlags::from_bits(args.args[3] as u32);
    let dest_ptr = args.args[4];
    let addrlen_raw = args.args[5];

    let dest = if dest_ptr != 0 {
        let addrlen = match socklen_from_arg(addrlen_raw) {
            Ok(l) => l,
            Err(err) => return err.into(),
        };
        match ctx.read_sockaddr(dest_ptr, addrlen) {
            Ok(a) => Some(a),
            Err(err) => return err.into(),
        }
    } else {
        None
    };

    let len = usize::try_from(len_raw)
        .unwrap_or(MAX_SOCK_IO)
        .min(MAX_SOCK_IO);
    let mut data = vec![0u8; len];
    if len > 0
        && let Err(err) = ctx.copy_in(buf_ptr, &mut data)
    {
        return err.into();
    }

    let creds = caller_creds(ctx);
    let dontwait = flags.contains(MsgFlags::DONTWAIT);

    loop {
        match net.sendto_with_creds(
            vfs,
            ctx.thread,
            fd_table,
            fd,
            &data,
            flags,
            dest.as_ref(),
            creds,
        ) {
            Ok(n) => return SyscallOutcome::Return(n as u64),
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
                if let Err(outcome) = wait_for_fd_readiness(ctx, fd, PollEvents::OUT) {
                    return outcome;
                }
            }
            Err(err) => return err.into(),
        }
    }
}
