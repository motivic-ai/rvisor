//! `lchown(2)` — x86-64 legacy `fchownat(AT_FDCWD, path, uid, gid, AT_SYMLINK_NOFOLLOW)`.

use rvisor_kernel_arch::x86_64::syscall::SYS_LCHOWN as SYS_LCHOWN_X86_64;
use rvisor_kernel_abi::fcntl::AT_FDCWD;

use crate::sys::_fs::AT_SYMLINK_NOFOLLOW;
use crate::sys::fchownat::fchownat_impl;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "lchown";
pub const SYSCALL_NR_ARM64: Option<usize> = None;
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_LCHOWN_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    fchownat_impl(ctx, AT_FDCWD, args.args[0], args.args[1], args.args[2], AT_SYMLINK_NOFOLLOW)
}
