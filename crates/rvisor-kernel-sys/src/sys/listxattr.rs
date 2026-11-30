//! `listxattr(2)` — list extended attribute names.

use crate::sys::_fs::{XattrOp, XattrTarget, xattr_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "listxattr";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(11);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(194);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    xattr_impl(ctx, XattrTarget::Path { follow: true }, XattrOp::List, args)
}
