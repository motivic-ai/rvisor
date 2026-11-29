//! `eventfd2(2)` — create an eventfd (`EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC`).

use rvisor_kernel_arch::arm64::syscall::SYS_EVENTFD2 as SYS_EVENTFD2_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_EVENTFD2 as SYS_EVENTFD2_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::require_vfs;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "eventfd2";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_EVENTFD2_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EVENTFD2_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    vfs.create_eventfd(ctx.thread, fd_table, args.args[0] as u32, args.args[1] as u32)
        .map(u64::from)
        .into()
}
