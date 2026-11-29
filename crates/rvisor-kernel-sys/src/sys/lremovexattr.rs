//! `lremovexattr(2)` — remove an extended attribute of a symlink itself.

use crate::sys::_fs::{XattrOp, XattrTarget, xattr_impl};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "lremovexattr";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(15);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(198);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    xattr_impl(ctx, XattrTarget::Path { follow: false }, XattrOp::Change, args)
}
