//! `lgetxattr(2)` — read an extended attribute of a symlink itself.

use crate::sys::_fs::{XattrOp, XattrTarget, xattr_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "lgetxattr";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(9);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(192);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    xattr_impl(ctx, XattrTarget::Path { follow: false }, XattrOp::Other, args)
}
