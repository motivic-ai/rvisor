//! Linux VFS ABI constants, file-mode helpers, open flags, poll events, and metadata types.

use core::ops::{BitAnd, BitOr, BitOrAssign};

use rvisor_kernel_abi::errno::Errno;

/// Maximum length of a single path component (`NAME_MAX`).
pub const NAME_MAX: usize = 255;

/// Maximum length of a complete pathname (`PATH_MAX`).
pub const PATH_MAX: usize = 4096;

/// Maximum nested symlink expansions during a single path lookup (`MAXSYMLINKS`).
pub const MAXSYMLINKS: usize = 40;

// ---------------------------------------------------------------------------
// File type and permission bits (`include/uapi/linux/stat.h`)
// ---------------------------------------------------------------------------

pub const S_IFMT: u32 = 0o170_000;
pub const S_IFSOCK: u32 = 0o140_000;
pub const S_IFLNK: u32 = 0o120_000;
pub const S_IFREG: u32 = 0o100_000;
pub const S_IFBLK: u32 = 0o060_000;
pub const S_IFDIR: u32 = 0o040_000;
pub const S_IFCHR: u32 = 0o020_000;
pub const S_IFIFO: u32 = 0o010_000;

pub const S_ISUID: u32 = 0o4000;
pub const S_ISGID: u32 = 0o2000;
pub const S_ISVTX: u32 = 0o1000;
pub const S_ALLPERMS: u32 = 0o7777;

/// Extract the `S_IFMT` file-type bits from a POSIX mode.
#[inline]
pub const fn file_type(mode: u32) -> u32 {
    mode & S_IFMT
}

#[inline]
pub const fn is_dir(mode: u32) -> bool {
    file_type(mode) == S_IFDIR
}

#[inline]
pub const fn is_reg(mode: u32) -> bool {
    file_type(mode) == S_IFREG
}

#[inline]
pub const fn is_symlink(mode: u32) -> bool {
    file_type(mode) == S_IFLNK
}

#[inline]
pub const fn is_chr(mode: u32) -> bool {
    file_type(mode) == S_IFCHR
}

#[inline]
pub const fn is_fifo(mode: u32) -> bool {
    file_type(mode) == S_IFIFO
}

#[inline]
pub const fn is_blk(mode: u32) -> bool {
    file_type(mode) == S_IFBLK
}

#[inline]
pub const fn is_sock(mode: u32) -> bool {
    file_type(mode) == S_IFSOCK
}

/// Convert `S_IF*` mode bits to Linux `getdents64` `d_type`.
#[inline]
pub const fn mode_to_dtype(mode: u32) -> u8 {
    match file_type(mode) {
        S_IFIFO => DT_FIFO,
        S_IFCHR => DT_CHR,
        S_IFDIR => DT_DIR,
        S_IFBLK => DT_BLK,
        S_IFREG => DT_REG,
        S_IFLNK => DT_LNK,
        S_IFSOCK => DT_SOCK,
        _ => DT_UNKNOWN,
    }
}

// `d_type` constants for `getdents64`.
pub const DT_UNKNOWN: u8 = 0;
pub const DT_FIFO: u8 = 1;
pub const DT_CHR: u8 = 2;
pub const DT_DIR: u8 = 4;
pub const DT_BLK: u8 = 6;
pub const DT_REG: u8 = 8;
pub const DT_LNK: u8 = 10;
pub const DT_SOCK: u8 = 12;

// ---------------------------------------------------------------------------
// Open flags (`include/uapi/asm-generic/fcntl.h`)
// ---------------------------------------------------------------------------

pub const O_ACCMODE: u32 = 0o000_0003;
pub const O_RDONLY: u32 = 0o000_0000;
pub const O_WRONLY: u32 = 0o000_0001;
pub const O_RDWR: u32 = 0o000_0002;
pub const O_CREAT: u32 = 0o000_0100;
pub const O_EXCL: u32 = 0o000_0200;
pub const O_NOCTTY: u32 = 0o000_0400;
pub const O_TRUNC: u32 = 0o000_1000;
pub const O_APPEND: u32 = 0o000_2000;
pub const O_NONBLOCK: u32 = 0o000_4000;
pub const O_DIRECT: u32 = 0o004_0000;
pub const O_LARGEFILE: u32 = 0o010_0000;
pub const O_DIRECTORY: u32 = 0o020_0000;
pub const O_NOFOLLOW: u32 = 0o040_0000;
pub const O_CLOEXEC: u32 = 0o200_0000;
pub const O_PATH: u32 = 0o1000_0000;

/// Per-descriptor flag bit (`fcntl(F_GETFD/F_SETFD)`).
pub const FD_CLOEXEC: u32 = 1;

/// Special dirfd value meaning current working directory (`openat`, `statat`, ...).
pub const AT_FDCWD: i32 = -100;
pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
pub const AT_REMOVEDIR: u32 = 0x200;
pub const AT_EMPTY_PATH: u32 = 0x1000;

/// `renameat2` flags.
pub const RENAME_NOREPLACE: u32 = 1 << 0;
pub const RENAME_EXCHANGE: u32 = 1 << 1;

/// `lseek` whence values.
pub const SEEK_SET: i32 = 0;
pub const SEEK_CUR: i32 = 1;
pub const SEEK_END: i32 = 2;

/// Status flags mutable via `fcntl(F_SETFL)`.
pub const SETFL_MASK: u32 = O_APPEND | O_NONBLOCK | O_DIRECT;

/// Strongly typed wrapper around Linux `O_*` open flags.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct OpenFlags(pub u32);

impl OpenFlags {
    pub const RDONLY: Self = Self(O_RDONLY);
    pub const WRONLY: Self = Self(O_WRONLY);
    pub const RDWR: Self = Self(O_RDWR);
    pub const CREAT: Self = Self(O_CREAT);
    pub const EXCL: Self = Self(O_EXCL);
    pub const TRUNC: Self = Self(O_TRUNC);
    pub const APPEND: Self = Self(O_APPEND);
    pub const NONBLOCK: Self = Self(O_NONBLOCK);
    pub const DIRECT: Self = Self(O_DIRECT);
    pub const LARGEFILE: Self = Self(O_LARGEFILE);
    pub const DIRECTORY: Self = Self(O_DIRECTORY);
    pub const NOFOLLOW: Self = Self(O_NOFOLLOW);
    pub const CLOEXEC: Self = Self(O_CLOEXEC);
    pub const PATH: Self = Self(O_PATH);

    #[inline]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn access_mode(self) -> u32 {
        self.0 & O_ACCMODE
    }

    #[inline]
    pub const fn is_readable(self) -> bool {
        if self.contains(Self::PATH) {
            return false;
        }
        let acc = self.access_mode();
        acc == O_RDONLY || acc == O_RDWR
    }

    #[inline]
    pub const fn is_writable(self) -> bool {
        if self.contains(Self::PATH) {
            return false;
        }
        let acc = self.access_mode();
        acc == O_WRONLY || acc == O_RDWR
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Mask off creation/lookup-only flags when storing persistent status flags on a `FileDescription`.
    #[inline]
    pub const fn status_bits(self) -> u32 {
        self.0 & !(O_CREAT | O_EXCL | O_TRUNC | O_NOCTTY | O_CLOEXEC | O_NOFOLLOW)
    }
}

impl BitOr for OpenFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for OpenFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for OpenFlags {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Typed `lseek(2)` origin + offset.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

impl SeekFrom {
    pub fn from_raw(whence: i32, offset: i64) -> Result<Self, Errno> {
        match whence {
            SEEK_SET => {
                if offset < 0 {
                    Err(Errno::EINVAL)
                } else {
                    Ok(Self::Start(offset as u64))
                }
            }
            SEEK_CUR => Ok(Self::Current(offset)),
            SEEK_END => Ok(Self::End(offset)),
            _ => Err(Errno::EINVAL),
        }
    }
}

/// Linux `POLL*` readiness event bitmask shared across VFS, attribute files, pipes, and sockets.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct PollEvents(pub u32);

impl PollEvents {
    pub const EMPTY: Self = Self(0);
    pub const IN: Self = Self(0x0001);
    pub const PRI: Self = Self(0x0002);
    pub const OUT: Self = Self(0x0004);
    pub const ERR: Self = Self(0x0008);
    pub const HUP: Self = Self(0x0010);
    pub const NVAL: Self = Self(0x0020);
    pub const RDNORM: Self = Self(0x0040);
    pub const RDBAND: Self = Self(0x0080);
    pub const WRNORM: Self = Self(0x0100);
    pub const WRBAND: Self = Self(0x0200);
    pub const RDHUP: Self = Self(0x2000);

    /// Expand Linux `POLLIN -> POLLRDNORM` and `POLLOUT -> POLLWRNORM` aliases.
    #[inline]
    pub const fn with_norm_aliases(self) -> Self {
        let mut bits = self.0;
        if (bits & Self::IN.0) != 0 {
            bits |= Self::RDNORM.0;
        }
        if (bits & Self::OUT.0) != 0 {
            bits |= Self::WRNORM.0;
        }
        Self(bits)
    }

    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for PollEvents {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for PollEvents {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for PollEvents {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Mount flags (`MS_*` subset).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct MountFlags(pub u32);

impl MountFlags {
    pub const EMPTY: Self = Self(0);
    pub const RDONLY: Self = Self(1 << 0);
    pub const NOSUID: Self = Self(1 << 1);
    pub const NODEV: Self = Self(1 << 2);
    pub const NOEXEC: Self = Self(1 << 3);

    #[inline]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }
}

impl BitOr for MountFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Architecture-neutral stat metadata returned by VFS `stat` / `fstat`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub size: u64,
    pub blksize: u32,
    pub blocks: u64,
    pub atime_ns: u64,
    pub mtime_ns: u64,
    pub ctime_ns: u64,
}

/// Single directory entry returned by `readdir` / `getdents64`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dirent {
    pub ino: u64,
    pub d_type: u8,
    pub name: Vec<u8>,
}

/// Validate a single path component name (non-empty, `<= NAME_MAX`, no `/` or `\0`).
#[inline]
pub fn validate_component_name(name: &[u8]) -> Result<(), Errno> {
    if name.is_empty() {
        return Err(Errno::ENOENT);
    }
    if name.len() > NAME_MAX {
        return Err(Errno::ENAMETOOLONG);
    }
    if name.contains(&b'/') || name.contains(&0) {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

/// Encode Linux device major/minor numbers into `st_rdev` (`gnu_dev_makedev` / `new_encode_dev`).
#[inline]
pub const fn makedev(major: u32, minor: u32) -> u64 {
    let maj = major as u64;
    let min = minor as u64;
    ((maj & 0xffff_f000) << 32)
        | ((maj & 0x0000_0fff) << 8)
        | ((min & 0xffff_ff00) << 12)
        | (min & 0x0000_00ff)
}

/// Extract Linux major device number from `st_rdev`.
#[inline]
pub const fn major(dev: u64) -> u32 {
    (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0x0000_0fff)) as u32
}

/// Extract Linux minor device number from `st_rdev`.
#[inline]
pub const fn minor(dev: u64) -> u32 {
    (((dev >> 12) & 0xffff_ff00) | (dev & 0x0000_00ff)) as u32
}

/// Timestamp update specification for `utimensat` / `futimens`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UtimeSpec {
    /// Leave timestamp unchanged (`UTIME_OMIT`).
    Omit,
    /// Set timestamp to current realtime clock (`UTIME_NOW`).
    Now,
    /// Set timestamp to an explicit nanoseconds-since-epoch value.
    Set(u64),
}
