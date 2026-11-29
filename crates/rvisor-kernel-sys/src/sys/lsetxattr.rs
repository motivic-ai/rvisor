//! `lsetxattr(2)` — set an extended attribute of a symlink itself.

use crate::sys::_fs::{XattrOp, XattrTarget, xattr_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "lsetxattr";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(6);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(189);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    xattr_impl(ctx, XattrTarget::Path { follow: false }, XattrOp::Change, args)
}
