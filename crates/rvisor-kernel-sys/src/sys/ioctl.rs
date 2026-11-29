//! `ioctl(2)` — handle `FIONREAD`, `FIONBIO`, `SIOCGIF*` interface queries via
//! `NetSubsystem::socket_ifreq_ioctl`, and fall back to `Vfs::ioctl`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_IOCTL as SYS_IOCTL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_IOCTL as SYS_IOCTL_X86_64;
use rvisor_kernel_fs::FileKind;
use rvisor_kernel_net::sockabi::{
    FIONBIO, FIONREAD, IFREQ_LEN, SIOCGIFADDR, SIOCGIFFLAGS, SIOCGIFHWADDR, SIOCGIFINDEX,
    SIOCGIFMTU, SIOCGIFNETMASK,
};

use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "ioctl";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_IOCTL_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_IOCTL_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let fd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let cmd = args.args[1] & 0xffff_ffff;
    let arg = args.args[2];

    match cmd {
        FIONREAD => {
            let n = match vfs.ioctl(ctx.thread, fd_table, fd, FIONREAD, 0) {
                Ok(n) => n,
                Err(err) => return err.into(),
            };
            let val = n.min(i32::MAX as u64) as i32;
            match ctx.write_i32(arg, val) {
                Ok(()) => SyscallOutcome::Return(0),
                Err(err) => err.into(),
            }
        }
        FIONBIO => {
            let enable = match ctx.read_i32(arg) {
                Ok(v) => u64::from(v != 0),
                Err(err) => return err.into(),
            };
            match vfs.ioctl(ctx.thread, fd_table, fd, FIONBIO, enable) {
                Ok(_) => SyscallOutcome::Return(0),
                Err(err) => err.into(),
            }
        }
        SIOCGIFFLAGS | SIOCGIFADDR | SIOCGIFNETMASK | SIOCGIFMTU | SIOCGIFHWADDR | SIOCGIFINDEX => {
            let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
                Ok(p) => p,
                Err(err) => return err.into(),
            };
            let kind = {
                let pin = ctx.thread.pin();
                vfs.file_table()
                    .meta_lockfree(&pin, pinned.handle())
                    .map(|m| FileKind::from_raw(m.kind))
            };
            vfs.unpin_file(ctx.thread, pinned);
            let is_socket = matches!(
                kind,
                Some(FileKind::INET_SOCKET | FileKind::UNIX_SOCKET | FileKind::NETLINK_SOCKET)
            );
            if !is_socket {
                return Errno::ENOTTY.into();
            }
            let Some(net) = ctx.net else {
                return Errno::ENOSYS.into();
            };

            let mut ifreq = [0u8; IFREQ_LEN];
            if let Err(err) = ctx.copy_in(arg, &mut ifreq) {
                return err.into();
            }
            if let Err(err) = net.socket_ifreq_ioctl(cmd, &mut ifreq) {
                return err.into();
            }
            match ctx.copy_out(arg, &ifreq) {
                Ok(()) => SyscallOutcome::Return(0),
                Err(err) => err.into(),
            }
        }
        _ => match vfs.ioctl(ctx.thread, fd_table, fd, cmd, arg) {
            Ok(v) => SyscallOutcome::Return(v),
            Err(err) => err.into(),
        },
    }
}
