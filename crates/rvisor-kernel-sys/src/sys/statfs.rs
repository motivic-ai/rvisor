//! `statfs(2)` — `struct statfs` for the filesystem containing `path`.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_STATFS as SYS_STATFS_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_STATFS as SYS_STATFS_X86_64;
use rvisor_kernel_core::kind::Mount;
use rvisor_kernel_fs::{LookupFlags, MountFlags, Vfs};
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::sys::_fs::{STATFS_SIZE, encode_statfs, fs_magic, read_path, tri, with_at};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "statfs";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_STATFS_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_STATFS_X86_64 as usize);

/// Encode `struct statfs` for `mount` (shared with `fstatfs(2)`).
pub(crate) fn statfs_for_mount(
    vfs: &Vfs,
    thread: &RegisteredThread,
    mount: Handle<Mount>,
    dev: u64,
) -> Result<[u8; STATFS_SIZE], Errno> {
    let fs = vfs
        .mounts()
        .get_fs_for_thread(thread, mount)
        .ok_or(Errno::ENOENT)?;
    let flags = {
        let pin = thread.pin();
        vfs.mounts().meta_lockfree(&pin, mount)
    }
    .map_or(MountFlags::EMPTY, |m| MountFlags(m.flags));
    Ok(encode_statfs(
        fs_magic(fs.fs_type()),
        dev,
        flags,
        fs.usage(),
    ))
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let path = tri!(read_path(ctx, args.args[0]));
    let thread = &*ctx.thread;
    let buf = tri!(with_at(
        ctx,
        rvisor_kernel_abi::fcntl::AT_FDCWD,
        &path,
        |vfs, c| {
            let target = vfs.lookup_path(thread, c, &path, LookupFlags::FOLLOW_LAST_SYMLINK)?;
            let res = vfs
                .mounts()
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)
                .and_then(|fs| fs.stat_inode(target.inode))
                .and_then(|st| statfs_for_mount(vfs, thread, target.mount, st.dev));
            vfs.unpin_path(thread, target);
            res
        }
    ));
    tri!(ctx.copy_out(args.args[1], &buf));
    SyscallOutcome::Return(0)
}
