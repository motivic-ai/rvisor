//! `statx(2)` — `struct statx` (`STATX_BASIC_STATS`, `STATX_MNT_ID`,
//! `STATX_ATTR_MOUNT_ROOT`) for a `*at` path.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_STATX as SYS_STATX_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_STATX as SYS_STATX_X86_64;

use crate::sys::_fs::{
    AT_EMPTY_PATH, AT_NO_AUTOMOUNT, AT_STATX_SYNC_TYPE, AT_SYMLINK_NOFOLLOW, STATX_RESERVED,
    encode_statx, stat_at_with_mount, tri,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "statx";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_STATX_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_STATX_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let dirfd = args.args[0] as i32;
    let flags = args.args[2] as u32;
    let mask = args.args[3] as u32;
    let allowed = AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT | AT_STATX_SYNC_TYPE;
    if flags & !allowed != 0
        || flags & AT_STATX_SYNC_TYPE == AT_STATX_SYNC_TYPE
        || mask & STATX_RESERVED != 0
    {
        return Errno::EINVAL.into();
    }
    let (st, mount) = tri!(stat_at_with_mount(ctx, dirfd, args.args[1], flags));
    tri!(ctx.copy_out(args.args[4], &encode_statx(&st, mount)));
    SyscallOutcome::Return(0)
}
