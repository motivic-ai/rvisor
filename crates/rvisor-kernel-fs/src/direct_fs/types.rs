//! Option and metadata types for the zero-fork direct sandbox filesystem API.

use crate::abi::{
    DT_BLK, DT_CHR, DT_DIR, DT_FIFO, DT_LNK, DT_REG, DT_SOCK, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO,
    S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, Stat,
};
use crate::watch::DEFAULT_WATCH_CAPACITY;
use rvisor_kernel_abi::errno::Errno;

/// Common per-operation options for direct filesystem calls.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct DirectFsOptions {
    /// When `true`, execute with `DacCred::ROOT`; when `false` (default), use
    /// the sandbox's default credentials.
    pub as_root: bool,
}

/// High-level file type reported by [`DirectStat`] and [`DirectDirEntry`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DirectFileKind {
    Regular,
    Directory,
    Symlink,
    Fifo,
    CharDev,
    BlockDev,
    Socket,
    Other,
}

impl DirectFileKind {
    /// Derive [`DirectFileKind`] from POSIX `st_mode` file-type bits.
    #[inline]
    pub const fn from_mode(mode: u32) -> Self {
        match mode & S_IFMT {
            S_IFREG => Self::Regular,
            S_IFDIR => Self::Directory,
            S_IFLNK => Self::Symlink,
            S_IFIFO => Self::Fifo,
            S_IFCHR => Self::CharDev,
            S_IFBLK => Self::BlockDev,
            S_IFSOCK => Self::Socket,
            _ => Self::Other,
        }
    }

    /// Derive [`DirectFileKind`] from a directory entry `d_type` byte.
    #[inline]
    pub const fn from_dtype(d_type: u8) -> Self {
        match d_type {
            DT_REG => Self::Regular,
            DT_DIR => Self::Directory,
            DT_LNK => Self::Symlink,
            DT_FIFO => Self::Fifo,
            DT_CHR => Self::CharDev,
            DT_BLK => Self::BlockDev,
            DT_SOCK => Self::Socket,
            _ => Self::Other,
        }
    }
}

/// File metadata returned by [`super::DirectFsHandle::stat`] and [`super::DirectFsHandle::lstat`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectStat {
    pub kind: DirectFileKind,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub ino: u64,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub symlink_target: Option<String>,
}

impl DirectStat {
    /// Construct [`DirectStat`] from a VFS [`Stat`] and optional symlink target.
    pub fn from_vfs_stat(st: Stat, symlink_target: Option<String>) -> Self {
        Self {
            kind: DirectFileKind::from_mode(st.mode),
            size: st.size,
            mode: st.mode,
            uid: st.uid,
            gid: st.gid,
            nlink: u64::from(st.nlink),
            ino: st.ino,
            atime_ns: st.atime_ns as i64,
            mtime_ns: st.mtime_ns as i64,
            ctime_ns: st.ctime_ns as i64,
            symlink_target,
        }
    }
}

/// Directory entry returned by [`super::DirectFsHandle::ls`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectDirEntry {
    pub name: String,
    pub kind: DirectFileKind,
    pub ino: u64,
    pub size: u64,
    pub mode: u32,
    pub mtime_ns: i64,
}

/// Options for [`super::DirectFsHandle::open_write`] and [`super::DirectFsHandle::write_all`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirectWriteOptions {
    /// When `true`, write to a hidden sibling temp file and atomically rename into place on finish.
    pub atomic: bool,
    /// Permission mode bits applied when creating a new file (default `0o644`).
    pub mode: u32,
    /// Create missing parent directories before creating the file (default `false`).
    pub create_parents: bool,
    /// Execute as root (`DacCred::ROOT`) instead of the sandbox default credentials.
    pub as_root: bool,
}

impl Default for DirectWriteOptions {
    fn default() -> Self {
        Self {
            atomic: false,
            mode: 0o644,
            create_parents: false,
            as_root: false,
        }
    }
}

/// Options for [`super::DirectFsHandle::mkdir`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirectMkdirOptions {
    /// Permission mode bits for newly created directories (default `0o755`).
    pub mode: u32,
    /// Create missing intermediate parent directories (`mkdir -p`, default `false`).
    pub parents: bool,
    /// Execute as root (`DacCred::ROOT`) instead of the sandbox default credentials.
    pub as_root: bool,
}

impl Default for DirectMkdirOptions {
    fn default() -> Self {
        Self {
            mode: 0o755,
            parents: false,
            as_root: false,
        }
    }
}

/// Options for [`super::DirectFsHandle::rm`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct DirectRmOptions {
    /// Recursively remove directory contents without following symlinks (`rm -r`).
    pub recursive: bool,
    /// Ignore missing paths (`ENOENT` succeeds, `rm -f`).
    pub force: bool,
    /// Execute as root (`DacCred::ROOT`) instead of the sandbox default credentials.
    pub as_root: bool,
}

/// Options for [`super::DirectFsHandle::mv`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirectMvOptions {
    /// When `true` (default), overwrite an existing destination; when `false`, use `RENAME_NOREPLACE`.
    pub replace: bool,
    /// Execute as root (`DacCred::ROOT`) instead of the sandbox default credentials.
    pub as_root: bool,
}

impl Default for DirectMvOptions {
    fn default() -> Self {
        Self {
            replace: true,
            as_root: false,
        }
    }
}

/// Options for [`super::DirectFsHandle::watch`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DirectWatchOptions {
    /// Watch descendants recursively (`false` watches the target and direct children only).
    pub recursive: bool,
    /// Bounded subscriber event queue capacity (default `256`, clamped to `[16, 4096]`).
    pub capacity: usize,
    /// Check access as root (`DacCred::ROOT`) instead of the sandbox default credentials.
    pub as_root: bool,
}

impl Default for DirectWatchOptions {
    fn default() -> Self {
        Self {
            recursive: false,
            capacity: DEFAULT_WATCH_CAPACITY,
            as_root: false,
        }
    }
}

/// Validate a direct-FS path string (non-empty and free of interior NUL bytes).
#[inline]
pub(super) fn validate_direct_path(path: &str) -> Result<&[u8], Errno> {
    if path.is_empty() || path.as_bytes().contains(&0) {
        return Err(Errno::EINVAL);
    }
    Ok(path.as_bytes())
}
