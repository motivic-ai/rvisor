//! Architecture-neutral Linux `open(2)` / `fcntl(2)` flag constants (`uapi/asm-generic/fcntl.h`).
//!
//! Flags whose numeric values diverge between x86-64 and arm64 (`O_DIRECTORY`,
//! `O_NOFOLLOW`, `O_DIRECT`, `O_LARGEFILE`, `O_TMPFILE`) live in the
//! per-architecture modules [`crate::arm64`] and [`crate::x86_64`].

pub const O_ACCMODE: u32 = 0o0000_0003;
pub const O_RDONLY: u32 = 0o0000_0000;
pub const O_WRONLY: u32 = 0o0000_0001;
pub const O_RDWR: u32 = 0o0000_0002;
pub const O_CREAT: u32 = 0o0000_0100;
pub const O_EXCL: u32 = 0o0000_0200;
pub const O_NOCTTY: u32 = 0o0000_0400;
pub const O_TRUNC: u32 = 0o0000_1000;
pub const O_APPEND: u32 = 0o0000_2000;
pub const O_NONBLOCK: u32 = 0o0000_4000;
pub const O_DSYNC: u32 = 0o0001_0000;
pub const FASYNC: u32 = 0o0002_0000;
pub const O_NOATIME: u32 = 0o0100_0000;
pub const O_CLOEXEC: u32 = 0o0200_0000;
pub const O_SYNC: u32 = 0o0401_0000;
pub const O_PATH: u32 = 0o1000_0000;
/// Internal `O_TMPFILE` bit without `O_DIRECTORY`; combine with the target
/// architecture's `O_DIRECTORY` (or use `arm64::O_TMPFILE` / `x86_64::O_TMPFILE`).
pub const __O_TMPFILE: u32 = 0o2000_0000;

pub const F_DUPFD: i32 = 0;
pub const F_GETFD: i32 = 1;
pub const F_SETFD: i32 = 2;
pub const F_GETFL: i32 = 3;
pub const F_SETFL: i32 = 4;
pub const F_DUPFD_CLOEXEC: i32 = 1030;
pub const FD_CLOEXEC: u32 = 1;

pub const AT_FDCWD: i32 = -100;
pub const AT_SYMLINK_NOFOLLOW: u32 = 0x100;
pub const AT_REMOVEDIR: u32 = 0x200;
pub const AT_SYMLINK_FOLLOW: u32 = 0x400;
pub const AT_EMPTY_PATH: u32 = 0x1000;
