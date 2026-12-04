//! `epoll_pwait2(2)` — wait for events on an `epoll` descriptor with nanosecond `timespec`
//! timeout and optional atomic `sigmask`.

use rvisor_kernel_arch::arm64::syscall::SYS_EPOLL_PWAIT2 as SYS_EPOLL_PWAIT2_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_EPOLL_PWAIT2 as SYS_EPOLL_PWAIT2_X86_64;

use crate::sys::_sock::{EpollTimeout, epoll_wait_timeout_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "epoll_pwait2";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EPOLL_PWAIT2_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EPOLL_PWAIT2_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    epoll_wait_timeout_impl(
        ctx,
        args.args[0],
        args.args[1],
        args.args[2] as i32,
        EpollTimeout::TimespecPtr(args.args[3]),
        args.args[4],
        args.args[5],
    )
}
