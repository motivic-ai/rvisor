//! `ioctl(2)` — handle `FIONREAD`, `TIOCOUTQ`, `FIONBIO`, `SIOCGIF*` interface queries via
//! `NetSubsystem::socket_ifreq_ioctl`, terminal ioctls (`_tty`), and fall back to
//! `Vfs::ioctl_with_memory`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::O_NONBLOCK;
use rvisor_kernel_arch::arm64::syscall::SYS_IOCTL as SYS_IOCTL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_IOCTL as SYS_IOCTL_X86_64;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_fs::{FileKind, GuestMemoryIo, OpenFlags, PinnedBacking};
use rvisor_kernel_mm::MmError;
use rvisor_kernel_net::sockabi::{
    FIONBIO, FIONREAD, IFREQ_LEN, SIOCGIFADDR, SIOCGIFFLAGS, SIOCGIFHWADDR, SIOCGIFINDEX,
    SIOCGIFMTU, SIOCGIFNETMASK, TIOCOUTQ,
};

use rvisor_kernel_table::Handle;

use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::sys::_tty::{is_tty_ioctl, tty_ioctl};
use crate::{GuestMm, SyscallArgs, SyscallCtx, SyscallOutcome};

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
        FIONREAD | TIOCOUTQ => {
            let n = match vfs.ioctl(ctx.thread, fd_table, fd, cmd, 0) {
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
            let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
                Ok(p) => p,
                Err(err) => return err.into(),
            };
            let cur_flags = {
                let pin = ctx.thread.pin();
                vfs.file_table().status_flags(&pin, pinned.handle())
            };
            let Some(cur_flags) = cur_flags else {
                vfs.unpin_file(ctx.thread, pinned);
                return Errno::EBADF.into();
            };
            if cur_flags.contains(OpenFlags::PATH) {
                vfs.unpin_file(ctx.thread, pinned);
                return Errno::EBADF.into();
            }
            let enable = match ctx.read_i32(arg) {
                Ok(v) => v != 0,
                Err(err) => {
                    vfs.unpin_file(ctx.thread, pinned);
                    return err.into();
                }
            };
            let res = {
                let pin = ctx.thread.pin();
                match vfs.file_table().status_flags(&pin, pinned.handle()) {
                    Some(flags) => {
                        let next = if enable {
                            flags | OpenFlags::NONBLOCK
                        } else {
                            OpenFlags::from_bits(flags.bits() & !O_NONBLOCK)
                        };
                        vfs.file_table().set_status_flags(&pin, pinned.handle(), next)
                    }
                    None => Err(Errno::EBADF),
                }
            };
            vfs.unpin_file(ctx.thread, pinned);
            match res {
                Ok(()) => SyscallOutcome::Return(0),
                Err(err) => err.into(),
            }
        }
        SIOCGIFFLAGS | SIOCGIFADDR | SIOCGIFNETMASK | SIOCGIFMTU | SIOCGIFHWADDR | SIOCGIFINDEX => {
            let pinned = match fd_table.get_and_pin(ctx.thread, vfs.file_table(), fd) {
                Ok(p) => p,
                Err(err) => return err.into(),
            };
            let (kind, flags) = {
                let pin = ctx.thread.pin();
                (
                    vfs.file_table()
                        .meta_lockfree(&pin, pinned.handle())
                        .map(|m| FileKind::from_raw(m.kind)),
                    vfs.file_table().status_flags(&pin, pinned.handle()),
                )
            };
            vfs.unpin_file(ctx.thread, pinned);
            let Some(flags) = flags else {
                return Errno::EBADF.into();
            };
            if flags.contains(OpenFlags::PATH) {
                return Errno::EBADF.into();
            }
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
        c if is_tty_ioctl(c) => tty_ioctl(ctx, vfs, fd_table, fd, cmd, arg),
        _ => {
            let mem = TaskMemory {
                mm: ctx.mm,
                address_space: ctx.address_space,
            };
            match vfs.ioctl_with_memory(ctx.thread, fd_table, fd, cmd, arg, &mem) {
                Ok(v) => SyscallOutcome::Return(v),
                Err(err) => err.into(),
            }
        }
    }
}

struct TaskMemory<'a> {
    mm: &'a dyn GuestMm,
    address_space: Handle<AddressSpace>,
}

impl GuestMemoryIo for TaskMemory<'_> {
    fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
        self.mm
            .copy_in(self.address_space, addr, dst)
            .map_err(MmError::to_errno)
    }

    fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno> {
        self.mm
            .copy_out(self.address_space, addr, src)
            .map_err(MmError::to_errno)
    }

    fn pin_backing(&self, addr: u64, len: u64, write: bool) -> Result<PinnedBacking, Errno> {
        let pinned = self
            .mm
            .pin_backing(self.address_space, addr, len, write)
            .map_err(MmError::to_errno)?;
        Ok(PinnedBacking {
            extent: pinned.extent,
            space_id: pinned.space_id,
            hold: pinned.hold,
        })
    }
}
