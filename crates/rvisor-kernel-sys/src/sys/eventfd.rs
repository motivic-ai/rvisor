//! `eventfd(2)` — x86-64 legacy `eventfd2(initval, 0)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_EVENTFD as SYS_EVENTFD_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::require_vfs;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "eventfd";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_EVENTFD_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    vfs.create_eventfd(ctx.thread, fd_table, args.args[0] as u32, 0)
        .map(u64::from)
        .into()
}
