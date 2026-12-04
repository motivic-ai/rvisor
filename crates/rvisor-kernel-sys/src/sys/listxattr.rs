//! `listxattr(2)` — list extended attribute names.

use rvisor_kernel_arch::arm64::syscall::SYS_LISTXATTR as SYS_LISTXATTR_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_LISTXATTR as SYS_LISTXATTR_X86_64;

use crate::sys::_fs::{XattrOp, XattrTarget, xattr_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "listxattr";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_LISTXATTR_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_LISTXATTR_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    xattr_impl(ctx, XattrTarget::Path { follow: true }, XattrOp::List, args)
}
