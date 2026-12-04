//! `fstatfs(2)` — `struct statfs` for an open descriptor (pipefs/sockfs/anon_inodefs magics).

use rvisor_kernel_arch::arm64::syscall::SYS_FSTATFS as SYS_FSTATFS_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FSTATFS as SYS_FSTATFS_X86_64;
use rvisor_kernel_fs::{FsUsage, MountFlags};

use crate::sys::_fs::{anon_magic, encode_statfs, file_info, tri};
use crate::sys::_sock::{fd_from_arg, require_vfs};
use crate::sys::statfs::statfs_for_mount;
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "fstatfs";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FSTATFS_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FSTATFS_X86_64 as usize);

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let (vfs, fd_table) = tri!(require_vfs(ctx));
    let fd = tri!(fd_from_arg(args.args[0]));
    let info = tri!(file_info(vfs, ctx.thread, fd_table, fd));
    let buf = if info.meta.mount.is_valid() {
        let dev = vfs.fstat(ctx.thread, fd_table, fd).map_or(0, |st| st.dev);
        tri!(statfs_for_mount(vfs, ctx.thread, info.meta.mount, dev))
    } else {
        encode_statfs(
            anon_magic(info.kind),
            0,
            MountFlags::EMPTY,
            FsUsage::default(),
        )
    };
    tri!(ctx.copy_out(args.args[1], &buf));
    SyscallOutcome::Return(0)
}
