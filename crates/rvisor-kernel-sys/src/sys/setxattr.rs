//! `setxattr(2)` — set an extended attribute.

use crate::sys::_fs::{XattrOp, XattrTarget, xattr_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "setxattr";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(5);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(188);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    xattr_impl(ctx, XattrTarget::Path { follow: true }, XattrOp::Change, args)
}
