//! `faccessat2(2)` — permission check for the (root) caller, honouring `AT_*` flags.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::AT_FDCWD;
use rvisor_kernel_arch::arm64::syscall::SYS_FACCESSAT2 as SYS_FACCESSAT2_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FACCESSAT2 as SYS_FACCESSAT2_X86_64;
use rvisor_kernel_fs::{DacCred, LookupFlags, MountFlags, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};

use crate::sys::_fs::{
    AT_EACCESS, AT_EMPTY_PATH, AT_SYMLINK_NOFOLLOW, caller_cred, file_info, read_path_raw,
    require_fs, tri, with_at,
};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "faccessat2";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FACCESSAT2_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FACCESSAT2_X86_64 as usize);

const W_OK: u32 = 2;

/// Linux `inode_permission`: `EROFS` on writes to regular files, directories,
/// and symlinks of a read-only mount; otherwise DAC check via `cred.check_inode`.
fn check_access(
    st_mode: u32,
    st_uid: u32,
    st_gid: u32,
    mount: MountFlags,
    mode: u32,
    cred: DacCred,
) -> Result<u64, Errno> {
    let fmt = st_mode & S_IFMT;
    if mode & W_OK != 0
        && mount.contains(MountFlags::RDONLY)
        && matches!(fmt, S_IFREG | S_IFDIR | S_IFLNK)
    {
        return Err(Errno::EROFS);
    }
    cred.check_inode(st_mode, st_uid, st_gid, mode)?;
    Ok(0)
}

/// Shared by `faccessat2(2)`, `faccessat(2)`, and x86-64 `access(2)`.
pub(crate) fn faccessat_impl(
    ctx: &mut SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    mode: u32,
    flags: u32,
) -> SyscallOutcome {
    if mode & !7 != 0 || flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return Errno::EINVAL.into();
    }
    let cred = caller_cred(ctx);
    let (vfs, fd_table, _) = tri!(require_fs(ctx));
    let thread = &*ctx.thread;
    let mut path = tri!(read_path_raw(ctx, path_ptr));
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return Errno::ENOENT.into();
        }
        if dirfd != AT_FDCWD {
            let fd = tri!(u32::try_from(dirfd).map_err(|_| Errno::EBADF));
            let info = tri!(file_info(vfs, thread, fd_table, fd));
            let st = tri!(vfs.fstat(thread, fd_table, fd));
            let mount = {
                let pin = thread.pin();
                vfs.mounts().meta_lockfree(&pin, info.meta.mount)
            };
            let mflags = mount.map_or(MountFlags::EMPTY, |m| MountFlags(m.flags));
            return check_access(st.mode, st.uid, st.gid, mflags, mode, cred).into();
        }
        path = b".".to_vec();
    }
    let lookup = if flags & AT_SYMLINK_NOFOLLOW != 0 {
        LookupFlags::EMPTY
    } else {
        LookupFlags::FOLLOW_LAST_SYMLINK
    } | cred.lookup_flags();
    with_at(ctx, dirfd, &path, |vfs, c| {
        let target = vfs.lookup_path(thread, c, &path, lookup)?;
        let res = (|| {
            let fs = vfs
                .mounts()
                .get_fs_for_thread(thread, target.mount)
                .ok_or(Errno::ENOENT)?;
            let st = fs.stat_inode(target.inode)?;
            let mount = {
                let pin = thread.pin();
                vfs.mounts().meta_lockfree(&pin, target.mount)
            };
            let mflags = mount.map_or(MountFlags::EMPTY, |m| MountFlags(m.flags));
            check_access(st.mode, st.uid, st.gid, mflags, mode, cred)
        })();
        vfs.unpin_path(thread, target);
        res
    })
    .into()
}

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    faccessat_impl(
        ctx,
        args.args[0] as i32,
        args.args[1],
        args.args[2] as u32,
        args.args[3] as u32,
    )
}
