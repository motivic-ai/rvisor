//! `epoll_ctl(2)` — add, modify, or remove an interest entry on an `epoll` descriptor.

use rvisor_kernel_abi::epoll::{EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_EPOLL_CTL as SYS_EPOLL_CTL_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_EPOLL_CTL as SYS_EPOLL_CTL_X86_64;

use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "epoll_ctl";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EPOLL_CTL_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EPOLL_CTL_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = match require_vfs(ctx) {
        Ok(v) => v,
        Err(err) => return err.into(),
    };
    let epfd = match fd_from_arg(args.args[0]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let op = args.args[1] as i32;
    let fd = match fd_from_arg(args.args[2]) {
        Ok(f) => f,
        Err(err) => return err.into(),
    };
    let event_ptr = args.args[3];

    let event = match op {
        EPOLL_CTL_DEL => None,
        EPOLL_CTL_ADD | EPOLL_CTL_MOD => {
            if event_ptr == 0 {
                return Errno::EFAULT.into();
            }
            match ctx.read_epoll_event(event_ptr) {
                Ok(ev) => Some(ev),
                Err(err) => return err.into(),
            }
        }
        _ => return Errno::EINVAL.into(),
    };

    match vfs.epoll_ctl_for_task(ctx.thread, fd_table, ctx.owner, epfd, op, fd, event) {
        Ok(()) => SyscallOutcome::Return(0),
        Err(err) => err.into(),
    }
}
