//! `renameat2(2)` — rename with `RENAME_NOREPLACE` / `RENAME_EXCHANGE`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_RENAMEAT2 as SYS_RENAMEAT2_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_RENAMEAT2 as SYS_RENAMEAT2_X86_64;
use rvisor_kernel_fs::{PinnedPath, RENAME_EXCHANGE, RENAME_NOREPLACE};

use crate::sys::_fs::{at_start, caller_cred, read_path, require_fs, tri};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "renameat2";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_RENAMEAT2_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_RENAMEAT2_X86_64 as usize);

const RENAME_WHITEOUT: u32 = 1 << 2;

/// Shared by `renameat2(2)`, `renameat(2)`, and x86-64 `rename(2)`.
pub(crate) fn renameat_impl(
    ctx: &mut SyscallCtx<'_>,
    old_dirfd: i32,
    old_ptr: u64,
    new_dirfd: i32,
    new_ptr: u64,
    flags: u32,
) -> SyscallOutcome {
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT) != 0
        || flags & RENAME_WHITEOUT != 0
        || flags & (RENAME_NOREPLACE | RENAME_EXCHANGE) == RENAME_NOREPLACE | RENAME_EXCHANGE
    {
        return Errno::EINVAL.into();
    }
    let (vfs, _, fs_ctx) = tri!(require_fs(ctx));
    let old = tri!(read_path(ctx, old_ptr));
    let new = tri!(read_path(ctx, new_ptr));
    let old_dir = tri!(at_start(ctx, old_dirfd, &old));
    let new_dir = match at_start(ctx, new_dirfd, &new) {
        Ok(d) => d,
        Err(err) => {
            if let Some(d) = old_dir {
                vfs.unpin_path(ctx.thread, d);
            }
            return err.into();
        }
    };
    let cred = caller_cred(ctx);
    let res = vfs.rename_at_with_cred(
        ctx.thread,
        fs_ctx,
        old_dir.as_ref().map(PinnedPath::as_handle),
        &old,
        new_dir.as_ref().map(PinnedPath::as_handle),
        &new,
        flags,
        cred,
    );
    for d in [old_dir, new_dir].into_iter().flatten() {
        vfs.unpin_path(ctx.thread, d);
    }
    res.map(|()| 0).into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    renameat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2] as i32,
        args.args[3],
        args.args[4] as u32,
    )
}
