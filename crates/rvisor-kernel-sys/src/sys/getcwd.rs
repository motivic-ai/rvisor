//! `getcwd(2)` — copy the NUL-terminated working directory (relative to `root`).

use rvisor_kernel_arch::arm64::syscall::SYS_GETCWD as SYS_GETCWD_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_GETCWD as SYS_GETCWD_X86_64;
use rvisor_kernel_abi::errno::Errno;

use crate::sys::_fs::{require_fs, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "getcwd";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_GETCWD_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_GETCWD_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, _, fs_ctx) = tri!(require_fs(ctx));
    let (root, cwd) = tri!(
        vfs.fs_contexts()
            .pin_root_and_cwd(ctx.thread, vfs.mounts(), fs_ctx)
    );
    let mounts = vfs.mounts();
    let cwd_path = mounts.resolve_dentry_path(ctx.thread, cwd.mount, cwd.dentry);
    let root_path = mounts.resolve_dentry_path(ctx.thread, root.mount, root.dentry);
    vfs.unpin_path(ctx.thread, cwd);
    vfs.unpin_path(ctx.thread, root);
    let Some(path) = cwd_path else {
        return Errno::ENOENT.into();
    };
    let path = match root_path.as_deref() {
        Some(r) if r != "/" => match path.strip_prefix(r) {
            Some("") => "/".to_owned(),
            Some(rest) if rest.starts_with('/') => rest.to_owned(),
            _ => path,
        },
        _ => path,
    };
    let mut bytes = path.into_bytes();
    bytes.push(0);
    if bytes.len() as u64 > args.args[1] {
        return Errno::ERANGE.into();
    }
    tri!(ctx.copy_out(args.args[0], &bytes));
    SyscallOutcome::Return(bytes.len() as u64)
}
