//! Shared helpers for file and VFS syscalls: guest paths, `*at` directory resolution,
//! architecture-exact `struct stat` / `struct statx` / `struct statfs` encoding, and iovecs.
//!
//! Underscore-prefixed so `build.rs` does NOT register this file as a syscall.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::fcntl::AT_FDCWD;
use rvisor_kernel_abi::signal::{SI_USER, SIGXFSZ};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_arch::ArchKind;
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_fs::{
    DacCred, FdTable, FileDescMeta, FileKind, FsUsage, LookupFlags, MountFlags, OpenFlags,
    PATH_MAX, PathHandle, PinnedPath, SeekFrom, Stat, Vfs, major, minor,
};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::{RLIM_INFINITY, RLIMIT_FSIZE};

use crate::sys::_sock::{MAX_RW_COUNT, MAX_SOCK_IO, UIO_MAXIOV, fd_from_arg, require_vfs};
use crate::{SyscallArgs, SyscallCtx, SyscallOutcome};

// Linux arm64 (`include/uapi/asm-generic/unistd.h`) numbers missing from `rvisor-kernel-arch`.
pub(crate) const ARM64_SYS_MKNODAT: usize = 33;
pub(crate) const ARM64_SYS_SYMLINKAT: usize = 36;
pub(crate) const ARM64_SYS_LINKAT: usize = 37;
pub(crate) const ARM64_SYS_STATFS: usize = 43;
pub(crate) const ARM64_SYS_FSTATFS: usize = 44;
pub(crate) const ARM64_SYS_TRUNCATE: usize = 45;
pub(crate) const ARM64_SYS_FTRUNCATE: usize = 46;
pub(crate) const ARM64_SYS_FCHDIR: usize = 50;
pub(crate) const ARM64_SYS_FCHMOD: usize = 52;
pub(crate) const ARM64_SYS_FCHMODAT: usize = 53;
pub(crate) const ARM64_SYS_FCHOWNAT: usize = 54;
pub(crate) const ARM64_SYS_FCHOWN: usize = 55;
pub(crate) const ARM64_SYS_PREAD64: usize = 67;
pub(crate) const ARM64_SYS_PWRITE64: usize = 68;
pub(crate) const ARM64_SYS_PREADV: usize = 69;
pub(crate) const ARM64_SYS_PWRITEV: usize = 70;
pub(crate) const ARM64_SYS_SENDFILE: usize = 71;
pub(crate) const ARM64_SYS_FSYNC: usize = 82;
pub(crate) const ARM64_SYS_FDATASYNC: usize = 83;
pub(crate) const ARM64_SYS_UTIMENSAT: usize = 88;
pub(crate) const ARM64_SYS_UMASK: usize = 166;
pub(crate) const ARM64_SYS_RENAMEAT2: usize = 276;
pub(crate) const ARM64_SYS_STATX: usize = 291;
pub(crate) const ARM64_SYS_FACCESSAT2: usize = 439;

pub(crate) const AT_SYMLINK_NOFOLLOW: u32 = rvisor_kernel_abi::fcntl::AT_SYMLINK_NOFOLLOW;
pub(crate) const AT_EMPTY_PATH: u32 = rvisor_kernel_abi::fcntl::AT_EMPTY_PATH;
pub(crate) const AT_NO_AUTOMOUNT: u32 = 0x800;
pub(crate) const AT_STATX_SYNC_TYPE: u32 = 0x6000;
pub(crate) const AT_EACCESS: u32 = 0x200;

/// Size of the guest `struct statx` (identical on arm64 and x86-64).
pub(crate) const STATX_SIZE: usize = 256;
/// `STATX_BASIC_STATS`: every field `struct stat` carries.
pub(crate) const STATX_BASIC_STATS: u32 = 0x7ff;
pub(crate) const STATX_RESERVED: u32 = 0x8000_0000;
pub(crate) const STATX_MNT_ID: u32 = 0x1000;
pub(crate) const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;
/// Size of the guest `struct statfs` (identical on arm64 and x86-64).
pub(crate) const STATFS_SIZE: usize = 120;

/// Unwrap a `Result<T, Errno>` inside a handler returning `SyscallOutcome`.
macro_rules! tri {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(err) => return $crate::SyscallOutcome::Error(err),
        }
    };
}
pub(crate) use tri;

/// Read a NUL-terminated guest path (`EFAULT`, `ENAMETOOLONG`), allowing the empty string.
pub(crate) fn read_path_raw(ctx: &SyscallCtx<'_>, ptr: u64) -> Result<Vec<u8>, Errno> {
    ctx.read_c_string(ptr, PATH_MAX - 1)
}

/// Read a guest path that must be non-empty (`ENOENT` otherwise).
pub(crate) fn read_path(ctx: &SyscallCtx<'_>, ptr: u64) -> Result<Vec<u8>, Errno> {
    let path = read_path_raw(ctx, ptr)?;
    if path.is_empty() {
        return Err(Errno::ENOENT);
    }
    Ok(path)
}

/// Caller DAC credentials derived from the current task's capabilities and `(fsuid, fsgid)`.
#[inline]
pub(crate) fn caller_cred(ctx: &SyscallCtx<'_>) -> DacCred {
    let creds = ctx.tasks.task_credentials(ctx.owner);
    DacCred::from_caps_and_ids(ctx.tasks.caps(ctx.owner.handle()), creds.fsuid, creds.fsgid)
}

/// Attached `(Vfs, FdTable, FsContext)`, or `ENOSYS`.
pub(crate) fn require_fs<'a>(
    ctx: &SyscallCtx<'a>,
) -> Result<(&'a Vfs, &'a FdTable, Handle<FsContext>), Errno> {
    let (vfs, fd_table) = require_vfs(ctx)?;
    let fs_ctx = ctx.fs_ctx.ok_or(Errno::ENOSYS)?;
    Ok((vfs, fd_table, fs_ctx))
}

/// Snapshot of an open file description's kind, status flags, and metadata.
pub(crate) struct FileInfo {
    pub kind: FileKind,
    pub flags: OpenFlags,
    pub meta: FileDescMeta,
}

pub(crate) fn file_info(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fd_table: &FdTable,
    fd: u32,
) -> Result<FileInfo, Errno> {
    let pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
    let info = {
        let pin = thread.pin();
        let meta = vfs.file_table().meta_lockfree(&pin, pinned.handle());
        let flags = vfs.file_table().status_flags(&pin, pinned.handle());
        meta.zip(flags)
    };
    vfs.unpin_file(thread, pinned);
    let (meta, flags) = info.ok_or(Errno::EBADF)?;
    Ok(FileInfo {
        kind: FileKind::from_raw(meta.kind),
        flags,
        meta,
    })
}

/// Pin the directory open at `dirfd` (`EBADF`, `ENOTDIR`).
pub(crate) fn pin_dirfd(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fd_table: &FdTable,
    dirfd: i32,
) -> Result<PinnedPath, Errno> {
    let fd = u32::try_from(dirfd).map_err(|_| Errno::EBADF)?;
    let pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
    let meta = {
        let pin = thread.pin();
        vfs.file_table().meta_lockfree(&pin, pinned.handle())
    };
    // The file pin keeps the dentry alive until `pin_path` takes its own pins.
    let res = match meta {
        None => Err(Errno::EBADF),
        Some(m) if FileKind::from_raw(m.kind) != FileKind::DIRECTORY || !m.mount.is_valid() => {
            Err(Errno::ENOTDIR)
        }
        Some(m) => vfs
            .mounts()
            .pin_path(
                thread,
                PathHandle {
                    mount: m.mount,
                    dentry: m.dentry,
                    inode: m.inode,
                },
            )
            .ok_or(Errno::ENOENT),
    };
    vfs.unpin_file(thread, pinned);
    res
}

/// Start directory for a `*at` path: `None` means the caller's `cwd`.
pub(crate) fn at_start(
    ctx: &SyscallCtx<'_>,
    dirfd: i32,
    path: &[u8],
) -> Result<Option<PinnedPath>, Errno> {
    if path.first() == Some(&b'/') || dirfd == AT_FDCWD {
        return Ok(None);
    }
    let (vfs, fd_table) = require_vfs(ctx)?;
    pin_dirfd(vfs, ctx.thread, fd_table, dirfd).map(Some)
}

/// Run `f` with an `FsContext` that resolves relative `path` from `dirfd` (`*at` semantics).
///
/// Absolute paths and `AT_FDCWD` use the caller's context directly; otherwise a temporary
/// context sharing the caller's `root`, `umask`, and controlling TTY is rooted at `dirfd`.
pub(crate) fn with_at<T>(
    ctx: &SyscallCtx<'_>,
    dirfd: i32,
    path: &[u8],
    f: impl FnOnce(&Vfs, Handle<FsContext>) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let (vfs, _, fs_ctx) = require_fs(ctx)?;
    let thread: &RegisteredThread = ctx.thread;
    let Some(dir) = at_start(ctx, dirfd, path)? else {
        return f(vfs, fs_ctx);
    };
    let (root, old_cwd) = match vfs
        .fs_contexts()
        .pin_root_and_cwd(thread, vfs.mounts(), fs_ctx)
    {
        Ok(pair) => pair,
        Err(err) => {
            vfs.unpin_path(thread, dir);
            return Err(err);
        }
    };
    vfs.unpin_path(thread, old_cwd);
    let umask = vfs.fs_contexts().umask(fs_ctx).unwrap_or(0o022);
    let ctty = vfs.controlling_tty(fs_ctx).ok().flatten();
    let tmp = vfs
        .fs_contexts()
        .create(thread, vfs.mounts(), root, dir, umask)?;
    if let Some(pty_id) = ctty {
        let _ = vfs.set_controlling_tty(tmp, Some(pty_id));
    }
    let res = f(vfs, tmp);
    vfs.unpin_fs_context(thread, tmp);
    res
}

/// Resolve the `Stat` named by a `*at` triple, honouring `AT_EMPTY_PATH` and
/// `AT_SYMLINK_NOFOLLOW` (caller validates the remaining flag bits).
pub(crate) fn stat_at(
    ctx: &SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    flags: u32,
) -> Result<Stat, Errno> {
    stat_at_with_mount(ctx, dirfd, path_ptr, flags).map(|(st, _)| st)
}

/// [`stat_at`] plus the `statx` mount attributes `(stx_mnt_id, is mount root)`.
pub(crate) fn stat_at_with_mount(
    ctx: &SyscallCtx<'_>,
    dirfd: i32,
    path_ptr: u64,
    flags: u32,
) -> Result<(Stat, Option<(u64, bool)>), Errno> {
    let empty_ok = flags & AT_EMPTY_PATH != 0;
    let path = if path_ptr == 0 && empty_ok {
        Vec::new()
    } else {
        read_path_raw(ctx, path_ptr)?
    };
    if path.is_empty() {
        if !empty_ok {
            return Err(Errno::ENOENT);
        }
        if dirfd != AT_FDCWD {
            let (vfs, fd_table) = require_vfs(ctx)?;
            let fd = u32::try_from(dirfd).map_err(|_| Errno::EBADF)?;
            return vfs.fstat_with_mount(ctx.thread, fd_table, fd);
        }
        return with_at(ctx, dirfd, b".", |vfs, c| {
            vfs.stat_with_mount(ctx.thread, c, b".", true)
        });
    }
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let cred = caller_cred(ctx);
    with_at(ctx, dirfd, &path, |vfs, c| {
        vfs.stat_with_mount_cred(ctx.thread, c, &path, follow, cred)
    })
}

#[inline]
fn ns_to_timespec(ns: u64) -> Timespec {
    Timespec {
        tv_sec: (ns / 1_000_000_000) as i64,
        tv_nsec: (ns % 1_000_000_000) as i64,
    }
}

/// Encode `st` as the guest architecture's `struct stat` (arm64 128 B, x86-64 144 B).
pub(crate) fn encode_stat(arch: ArchKind, st: &Stat) -> Vec<u8> {
    let (atim, mtim, ctim) = (
        ns_to_timespec(st.atime_ns),
        ns_to_timespec(st.mtime_ns),
        ns_to_timespec(st.ctime_ns),
    );
    match arch {
        ArchKind::Arm64 => rvisor_kernel_abi::arm64::Stat {
            st_dev: st.dev,
            st_ino: st.ino,
            st_mode: st.mode,
            st_nlink: st.nlink,
            st_uid: st.uid,
            st_gid: st.gid,
            st_rdev: st.rdev,
            st_size: st.size as i64,
            st_blksize: st.blksize as i32,
            st_blocks: st.blocks as i64,
            st_atim: atim,
            st_mtim: mtim,
            st_ctim: ctim,
            ..Default::default()
        }
        .to_le_bytes()
        .to_vec(),
        ArchKind::X86_64 => rvisor_kernel_abi::x86_64::Stat {
            st_dev: st.dev,
            st_ino: st.ino,
            st_nlink: u64::from(st.nlink),
            st_mode: st.mode,
            st_uid: st.uid,
            st_gid: st.gid,
            st_rdev: st.rdev,
            st_size: st.size as i64,
            st_blksize: i64::from(st.blksize),
            st_blocks: st.blocks as i64,
            st_atim: atim,
            st_mtim: mtim,
            st_ctim: ctim,
            ..Default::default()
        }
        .to_le_bytes()
        .to_vec(),
    }
}

/// Encode `st` as a Linux `struct statx` reporting `STATX_BASIC_STATS`, plus
/// `STATX_MNT_ID` and `STATX_ATTR_MOUNT_ROOT` when the mount is known.
pub(crate) fn encode_statx(st: &Stat, mount: Option<(u64, bool)>) -> [u8; STATX_SIZE] {
    let mut b = [0u8; STATX_SIZE];
    let mut put = |off: usize, bytes: &[u8]| b[off..off + bytes.len()].copy_from_slice(bytes);
    let mut mask = STATX_BASIC_STATS;
    if let Some((mnt_id, root)) = mount {
        mask |= STATX_MNT_ID;
        put(144, &mnt_id.to_le_bytes());
        if root {
            put(8, &STATX_ATTR_MOUNT_ROOT.to_le_bytes());
        }
    }
    put(56, &STATX_ATTR_MOUNT_ROOT.to_le_bytes());
    put(0, &mask.to_le_bytes());
    put(4, &st.blksize.to_le_bytes());
    put(16, &st.nlink.to_le_bytes());
    put(20, &st.uid.to_le_bytes());
    put(24, &st.gid.to_le_bytes());
    put(28, &(st.mode as u16).to_le_bytes());
    put(32, &st.ino.to_le_bytes());
    put(40, &st.size.to_le_bytes());
    put(48, &st.blocks.to_le_bytes());
    for (off, ns) in [(64, st.atime_ns), (96, st.ctime_ns), (112, st.mtime_ns)] {
        let ts = ns_to_timespec(ns);
        put(off, &ts.tv_sec.to_le_bytes());
        put(off + 8, &(ts.tv_nsec as u32).to_le_bytes());
    }
    put(128, &major(st.rdev).to_le_bytes());
    put(132, &minor(st.rdev).to_le_bytes());
    put(136, &major(st.dev).to_le_bytes());
    put(140, &minor(st.dev).to_le_bytes());
    b
}

/// Linux `f_type` magic for a mounted filesystem type name.
pub(crate) fn fs_magic(fs_type: &str) -> i64 {
    match fs_type {
        "tmpfs" | "devfs" => 0x0102_1994,
        "memfs" => 0x8584_58f6,
        "extentfs" => 0x794c_7630,
        "proc" => 0x9fa0,
        "sysfs" => 0x6265_6572,
        "cgroup2" => 0x6367_7270,
        "devpts" => 0x1cd1,
        _ => 0x0102_1994,
    }
}

/// Linux `f_type` magic for a mountless (anonymous) file kind.
pub(crate) fn anon_magic(kind: FileKind) -> i64 {
    match kind {
        FileKind::PIPE => 0x5049_5045,
        FileKind::UNIX_SOCKET | FileKind::INET_SOCKET | FileKind::NETLINK_SOCKET => 0x534f_434b,
        _ => 0x0904_1934,
    }
}

/// Encode a Linux `struct statfs` (120 B on both 64-bit architectures).
pub(crate) fn encode_statfs(
    magic: i64,
    dev: u64,
    mount_flags: MountFlags,
    usage: FsUsage,
) -> [u8; STATFS_SIZE] {
    const ST_VALID: i64 = 0x20;
    let mut b = [0u8; STATFS_SIZE];
    let mut put = |off: usize, bytes: &[u8]| b[off..off + bytes.len()].copy_from_slice(bytes);
    put(0, &magic.to_le_bytes());
    put(8, &4096i64.to_le_bytes());
    put(16, &(usage.total_bytes / 4096).to_le_bytes());
    put(24, &(usage.free_bytes / 4096).to_le_bytes());
    put(32, &(usage.free_bytes / 4096).to_le_bytes());
    put(40, &usage.total_inodes.to_le_bytes());
    put(48, &usage.free_inodes.to_le_bytes());
    put(56, &(dev as u32).to_le_bytes());
    put(60, &((dev >> 32) as u32).to_le_bytes());
    put(64, &255i64.to_le_bytes());
    put(72, &4096i64.to_le_bytes());
    // `MountFlags` bits match `ST_RDONLY | ST_NOSUID | ST_NODEV | ST_NOEXEC`.
    put(
        80,
        &(i64::from(mount_flags.bits() & 0xf) | ST_VALID).to_le_bytes(),
    );
    b
}

/// Read and validate a guest `iovec` array (`EINVAL` on bad count or `ssize_t` overflow),
/// capping the total at `MAX_RW_COUNT` like Linux `rw_copy_check_uvector`.
pub(crate) fn read_iovecs(
    ctx: &SyscallCtx<'_>,
    iov_ptr: u64,
    iovcnt: u64,
) -> Result<Vec<(u64, usize)>, Errno> {
    if iovcnt > UIO_MAXIOV as u64 {
        return Err(Errno::EINVAL);
    }
    let mut raw = vec![0u8; iovcnt as usize * 16];
    ctx.copy_in(iov_ptr, &mut raw)?;
    let mut total: u64 = 0;
    let mut out = Vec::with_capacity(iovcnt as usize);
    for chunk in raw.as_chunks::<16>().0 {
        let base = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
        if len > isize::MAX as u64 {
            return Err(Errno::EINVAL);
        }
        total = total.checked_add(len).ok_or(Errno::EINVAL)?;
        if total > isize::MAX as u64 {
            return Err(Errno::EINVAL);
        }
        out.push((base, len as usize));
    }
    let mut budget = MAX_RW_COUNT.min(MAX_SOCK_IO);
    for entry in &mut out {
        entry.1 = entry.1.min(budget);
        budget -= entry.1;
    }
    Ok(out)
}

/// Total byte length of `iovs`.
#[inline]
pub(crate) fn iov_total(iovs: &[(u64, usize)]) -> usize {
    iovs.iter().map(|&(_, len)| len).sum()
}

/// Enforce `RLIMIT_FSIZE` for a regular-file write of `len` bytes (`explicit_offset = None`
/// for `write`/`writev`, `Some(off)` for `pwrite64`/`pwritev`).
///
/// Mirrors Linux `generic_write_checks`:
/// - Non-regular files (pipes, sockets, `/dev/null`, etc.) and 0-byte writes are exempt.
/// - `O_APPEND` writes always start at the current file size (even for `pwrite*`).
/// - If `start_offset >= limit`: queue `SIGXFSZ` on the calling thread and return `Err(EFBIG)`.
/// - If `start_offset < limit` and `start_offset + len > limit`: truncate to `limit - start_offset`
///   without sending `SIGXFSZ`.
pub(crate) fn clamp_write_rlimit_fsize(
    ctx: &SyscallCtx<'_>,
    vfs: &Vfs,
    fd_table: &FdTable,
    fd: u32,
    explicit_offset: Option<u64>,
    len: usize,
) -> Result<usize, Errno> {
    if len == 0 {
        return Ok(0);
    }
    let limit = ctx
        .tasks
        .rlimit(ctx.thread_group, RLIMIT_FSIZE)
        .map_or(RLIM_INFINITY, |l| l.cur);
    if limit == RLIM_INFINITY {
        return Ok(len);
    }
    let Ok(info) = file_info(vfs, ctx.thread, fd_table, fd) else {
        return Ok(len);
    };
    if !matches!(
        info.kind,
        FileKind::REGULAR | FileKind::EXTENT_FILE | FileKind::MEMFD
    ) || info.flags.contains(OpenFlags::PATH)
        || !info.flags.is_writable()
    {
        return Ok(len);
    }
    let start_offset = if info.flags.contains(OpenFlags::APPEND) {
        vfs.fstat(ctx.thread, fd_table, fd)?.size
    } else if let Some(off) = explicit_offset {
        off
    } else {
        vfs.lseek(ctx.thread, fd_table, fd, SeekFrom::Current(0))?
    };
    if start_offset >= limit {
        let info = crate::sys::_task::user_siginfo(ctx, SIGXFSZ, SI_USER);
        let _ = ctx
            .tasks
            .queue_task_signal(ctx.owner.handle(), SIGXFSZ, info, ctx.thread);
        return Err(Errno::EFBIG);
    }
    let allowed = usize::try_from(limit - start_offset).unwrap_or(usize::MAX);
    Ok(len.min(allowed))
}

/// Gather up to `max_bytes` from guest `iovs` into one buffer, preserving partial copies
/// up to the faulting page boundary (`EFAULT` only if nothing could be copied).
pub(crate) fn gather_iovecs_capped(
    ctx: &SyscallCtx<'_>,
    iovs: &[(u64, usize)],
    max_bytes: usize,
) -> Result<Vec<u8>, Errno> {
    let cap = iov_total(iovs).min(max_bytes);
    let mut data = Vec::with_capacity(cap);
    for &(base, len) in iovs {
        let remaining = cap.saturating_sub(data.len());
        if remaining == 0 {
            break;
        }
        let n = len.min(remaining);
        if n == 0 {
            continue;
        }
        let start = data.len();
        data.resize(start + n, 0);
        match ctx.copy_in_partial(base, &mut data[start..]) {
            Ok(copied) => {
                data.truncate(start + copied);
                if copied < n {
                    break;
                }
            }
            Err(err) => {
                data.truncate(start);
                if data.is_empty() {
                    return Err(err);
                }
                break;
            }
        }
    }
    Ok(data)
}

/// Scatter `data` into guest `iovs`, returning bytes copied (`EFAULT` only if none).
pub(crate) fn scatter_iovecs(
    ctx: &SyscallCtx<'_>,
    iovs: &[(u64, usize)],
    data: &[u8],
) -> Result<usize, Errno> {
    let mut done = 0usize;
    for &(base, len) in iovs {
        if done == data.len() {
            break;
        }
        let n = len.min(data.len() - done);
        if let Err(err) = ctx.copy_out(base, &data[done..done + n]) {
            if done == 0 {
                return Err(err);
            }
            break;
        }
        done += n;
    }
    Ok(done)
}

/// Convert a raw signed file offset argument (`loff_t`) to `u64`, or `EINVAL` if negative.
#[inline]
pub(crate) fn offset_from_arg(raw: u64) -> Result<u64, Errno> {
    u64::try_from(raw as i64).map_err(|_| Errno::EINVAL)
}

/// What a `*xattr(2)` call names: a path (following a final symlink or not) or an fd.
pub(crate) enum XattrTarget {
    Path { follow: bool },
    Fd,
}

/// Linux `ENODATA` (61 on both architectures), not yet in `rvisor-kernel-abi`.
const ENODATA: Errno = Errno(61);
const XATTR_NAME_MAX: usize = 255;
const XATTR_SIZE_MAX: u64 = 65_536;
const XATTR_CREATE: u64 = 1;
const XATTR_REPLACE: u64 = 2;

#[derive(Clone, Copy)]
pub(crate) enum XattrOp {
    List,
    Get,
    Set,
    Remove,
}

/// The attribute name at `ptr`, as Linux `strncpy_from_user` into
/// `char[XATTR_NAME_MAX + 1]` takes it: empty or unterminated is `ERANGE`.
fn read_xattr_name(ctx: &SyscallCtx<'_>, ptr: u64) -> Result<Vec<u8>, Errno> {
    match ctx.read_c_string(ptr, XATTR_NAME_MAX) {
        Ok(name) if name.is_empty() => Err(Errno::ERANGE),
        Err(Errno::ENAMETOOLONG) => Err(Errno::ERANGE),
        other => other,
    }
}

/// Linux `xattr_resolve_name` over tmpfs's handlers: a known namespace needs a
/// non-empty suffix (`EINVAL`), anything else is `EOPNOTSUPP`.
fn check_xattr_namespace(name: &[u8]) -> Result<(), Errno> {
    if matches!(
        name,
        b"system.posix_acl_access" | b"system.posix_acl_default"
    ) {
        return Ok(());
    }
    for prefix in [&b"security."[..], b"trusted.", b"user."] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return if rest.is_empty() {
                Err(Errno::EINVAL)
            } else {
                Ok(())
            };
        }
    }
    Err(Errno::EOPNOTSUPP)
}

/// `*xattr(2)`: no filesystem here stores extended attributes. Arguments are
/// checked in Linux's order; then lists are empty, every name in a known
/// namespace is absent (`ENODATA`, which coreutils `ls -l` and `cp -a` take as
/// "no ACL, no label"; removing one is `ENODATA` too) and set is `EOPNOTSUPP`.
pub(crate) fn xattr_impl(
    ctx: &mut SyscallCtx<'_>,
    target: XattrTarget,
    op: XattrOp,
    args: &SyscallArgs,
) -> SyscallOutcome {
    let fd_first = matches!(target, XattrTarget::Fd);
    if fd_first {
        let (vfs, fd_table) = tri!(require_vfs(ctx));
        let fd = tri!(fd_from_arg(args.args[0]));
        tri!(file_info(vfs, ctx.thread, fd_table, fd));
    }
    // Linux copies set/remove arguments before the path walk, get's after it.
    let early_name = match op {
        XattrOp::Set => {
            let (size, value, flags) = (args.args[3], args.args[2], args.args[4]);
            if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
                return Errno::EINVAL.into();
            }
            let name = tri!(read_xattr_name(ctx, args.args[1]));
            if size > XATTR_SIZE_MAX {
                return Errno::E2BIG.into();
            }
            let mut buf = vec![0u8; size as usize];
            tri!(ctx.copy_in(value, &mut buf));
            Some(name)
        }
        XattrOp::Remove => Some(tri!(read_xattr_name(ctx, args.args[1]))),
        XattrOp::Get | XattrOp::List => None,
    };
    if let XattrTarget::Path { follow } = target {
        let path = tri!(read_path(ctx, args.args[0]));
        let flags = if follow {
            LookupFlags::FOLLOW_LAST_SYMLINK
        } else {
            LookupFlags::EMPTY
        };
        let thread = &*ctx.thread;
        tri!(with_at(ctx, AT_FDCWD, &path, |vfs, c| {
            let found = vfs.lookup_path(thread, c, &path, flags)?;
            vfs.unpin_path(thread, found);
            Ok(())
        }));
    }
    let name = match (op, early_name) {
        (XattrOp::List, _) => return SyscallOutcome::Return(0),
        (_, Some(name)) => name,
        (_, None) => tri!(read_xattr_name(ctx, args.args[1])),
    };
    tri!(check_xattr_namespace(&name));
    match op {
        XattrOp::Set => Errno::EOPNOTSUPP.into(),
        _ => ENODATA.into(),
    }
}
