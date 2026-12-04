//! `sendmmsg(2)` — send multiple messages on a socket in one syscall.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SENDMMSG as SYS_SENDMMSG_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SENDMMSG as SYS_SENDMMSG_X86_64;
use rvisor_kernel_fs::FileKind;
use rvisor_kernel_net::sockabi::LinuxMsgHdr;

use crate::sys::_fs::{file_info, tri};
use crate::sys::_sock::{UIO_MAXIOV, fd_from_arg, require_net};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "sendmmsg";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SENDMMSG_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SENDMMSG_X86_64 as usize);

/// Size of 64-bit Linux `struct mmsghdr` (`struct msghdr` (56 B) + `u32 msg_len` + 4 B pad).
const MMSGHDR_WIRE_LEN: usize = 64;
const MSG_LEN_OFFSET: u64 = LinuxMsgHdr::WIRE_LEN as u64;

#[inline]
fn is_socket_kind(kind: FileKind) -> bool {
    matches!(
        kind,
        FileKind::UNIX_SOCKET | FileKind::INET_SOCKET | FileKind::NETLINK_SOCKET
    )
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table, _net) = tri!(require_net(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let msgvec = args.args[1];
    let vlen = (args.args[2] as u32).min(UIO_MAXIOV as u32) as usize;
    let flags = args.args[3] as u32;

    // Validate the descriptor first so `vlen == 0` still reports `EBADF` / `ENOTSOCK`.
    let info = tri!(file_info(vfs, ctx.thread, fd_table, fd));
    if !is_socket_kind(info.kind) {
        return Errno::ENOTSOCK.into();
    }

    if vlen == 0 {
        return SyscallOutcome::Return(0);
    }

    let mut sent = 0usize;
    for i in 0..vlen {
        let Some(entry_ptr) = msgvec.checked_add((i * MMSGHDR_WIRE_LEN) as u64) else {
            return if sent > 0 {
                SyscallOutcome::Return(sent as u64)
            } else {
                Errno::EFAULT.into()
            };
        };

        let send_args = SyscallArgs {
            args: [u64::from(fd), entry_ptr, u64::from(flags), 0, 0, 0],
        };
        match crate::sys::sendmsg::handle(ctx, &send_args) {
            SyscallOutcome::Return(n) => {
                let len_bytes = (n as u32).to_le_bytes();
                let Some(len_ptr) = entry_ptr.checked_add(MSG_LEN_OFFSET) else {
                    return if sent > 0 {
                        SyscallOutcome::Return(sent as u64)
                    } else {
                        Errno::EFAULT.into()
                    };
                };
                if let Err(err) = ctx.copy_out(len_ptr, &len_bytes) {
                    return if sent > 0 {
                        SyscallOutcome::Return(sent as u64)
                    } else {
                        err.into()
                    };
                }
                sent += 1;
            }
            outcome => {
                return if sent > 0 {
                    SyscallOutcome::Return(sent as u64)
                } else {
                    outcome
                };
            }
        }
    }

    SyscallOutcome::Return(sent as u64)
}
