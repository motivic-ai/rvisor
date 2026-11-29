//! `fgetxattr(2)` — read an extended attribute of an open file.

use crate::sys::_fs::{XattrOp, XattrTarget, xattr_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fgetxattr";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(10);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(193);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    xattr_impl(ctx, XattrTarget::Fd, XattrOp::Other, args)
}
