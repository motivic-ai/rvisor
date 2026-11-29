//! `recvfrom(2)` — receive payload bytes from a socket with optional source `sockaddr`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::syscall::SYS_RECVFROM as SYS_RECVFROM_X86_64;
use rvisor_kernel_fs::PollEvents;
use rvisor_kernel_net::abi::MsgFlags;

use crate::sys::_sock::{
    ARM64_SYS_RECVFROM, MAX_SOCK_IO, fd_from_arg, is_fd_nonblock, require_net,
    wait_for_fd_readiness,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "recvfrom";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(ARM64_SYS_RECVFROM);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RECVFROM_X86_64 as usize);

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
    let src_ptr = args.args[4];
    let addrlen_ptr = args.args[5];

    if src_ptr != 0 {
        match ctx.read_i32(addrlen_ptr) {
            Ok(len) if len >= 0 => {}
            Ok(_) => return Errno::EINVAL.into(),
            Err(err) => return err.into(),
        }
    }

    let len = usize::try_from(len_raw)
        .unwrap_or(MAX_SOCK_IO)
        .min(MAX_SOCK_IO);
    if len > 0 && buf_ptr == 0 {
        return Errno::EFAULT.into();
    }
    let mut buf = vec![0u8; len];
    let dontwait = flags.contains(MsgFlags::DONTWAIT);

    loop {
        match net.recvfrom(vfs, ctx.thread, fd_table, fd, &mut buf, flags) {
            Ok((n, src_addr, _out_flags)) => {
                let copy_len = n.min(buf.len());
                if copy_len > 0
                    && let Err(err) = ctx.copy_out(buf_ptr, &buf[..copy_len])
                {
                    return err.into();
                }
                if src_ptr != 0 {
                    match src_addr {
                        Some(addr) => {
                            if let Err(err) = ctx.write_sockaddr(src_ptr, addrlen_ptr, &addr) {
                                return err.into();
                            }
                        }
                        None => {
                            if let Err(err) = ctx.write_u32(addrlen_ptr, 0) {
                                return err.into();
                            }
                        }
                    }
                }
                return SyscallOutcome::Return(n as u64);
            }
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
    }
}
