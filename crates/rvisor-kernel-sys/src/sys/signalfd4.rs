//! `signalfd4(2)` — create or update a file descriptor for accepting signals.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_SIGNALFD4 as SYS_SIGNALFD4_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_SIGNALFD4 as SYS_SIGNALFD4_X86_64;

use crate::sys::_fs::tri;
use crate::sys::_sock::require_vfs;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "signalfd4";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_SIGNALFD4_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_SIGNALFD4_X86_64 as usize);

pub(crate) fn signalfd4_impl(
    ctx: &mut SyscallCtx<'_>,
    fd: i32,
    mask_ptr: u64,
    sizemask: u64,
    flags: u32,
) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    if sizemask != 8 {
        return Errno::EINVAL.into();
    }
    let mask = tri!(ctx.read_sigset(mask_ptr));
    vfs.signalfd4(ctx.thread, fd_table, ctx.owner, fd, mask, flags)
        .map(u64::from)
        .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    signalfd4_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2],
        args.args[3] as u32,
    )
}
