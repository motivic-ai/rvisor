//! M2 VFS state snapshot capture, restore, and deterministic versioned binary codec
//! (`RVFS0001`).
//!
//! Captures and restores:
//! - Mutable `TmpFs` and `MemFs` mounts (directory trees, inline and F3 `FileContent`-backed
//!   paged regular files, symlinks, named FIFOs, hard links, unlinked-but-open inodes,
//!   permissions, uid/gid, timestamps, `MountFlags`, and `TmpFsConfig` quotas).
//! - Multi-process `FsContext`s (`cwd`, `root`, `umask`, controlling TTY ID).
//! - Deduplicated `OpenFileDescription`s shared across multiple `FdTable`s (`dup` / `fork`),
//!   preserving offsets, `OpenFlags`, and per-FD `FD_CLOEXEC`.
//! - IPC objects: anonymous and named FIFO pipes (unread ring-buffer bytes in FIFO order,
//!   capacity, open end kinds, `O_NONBLOCK`, shared pipe identity), `EventFd` (64-bit counter,
//!   `EFD_SEMAPHORE`, `EFD_NONBLOCK`), and `Epoll` instances with their registered interests.
//! - Standard character/virtual device files (`/dev/null`, `/dev/zero`, `/dev/full`,
//!   `/dev/random`, `/dev/urandom`).
//!
//! Fails closed with [`VfsSnapshotError::UnsupportedFileKind`] if any captured `FdTable`
//! holds an unsupported file kind, and with [`VfsSnapshotError::Corrupt`] on truncated,
//! oversized, or malformed `RVFS0001` buffers.

mod capture;
mod codec;
mod restore;
mod validate;

use crate::abi::{NAME_MAX, PATH_MAX};
use crate::fd_table::{FdTable, MAX_FD_LIMIT};
use crate::ops::FileKind;
use crate::pipe::MAX_PIPE_CAPACITY;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_table::Handle;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

/// Magic header identifying the `rvisor-kernel-fs` binary VFS snapshot wire format.
pub const VFS_SNAPSHOT_MAGIC: [u8; 8] = *b"RVFS0001";

/// Current wire-format version for [`VfsSnapshot`].
pub const VFS_SNAPSHOT_VERSION: u32 = 4;

// Strict decode bounds preventing OOM / panics on corrupt or adversarial inputs.
const MAX_MOUNTS: usize = 4_096;
const MAX_INODES_PER_MOUNT: usize = 1_000_000;
const MAX_DIRENTS_PER_DIR: usize = 1_000_000;
const MAX_PATH_LEN: usize = PATH_MAX;
const MAX_NAME_LEN: usize = NAME_MAX;
const MAX_FILE_PAYLOAD_LEN: usize = 256 * 1024 * 1024;
const MAX_PIPE_DATA_LEN: usize = MAX_PIPE_CAPACITY;
const MAX_OPAQUE_FILE_DATA_LEN: usize = 4_096;
const MAX_FS_CONTEXTS: usize = 65_536;
const MAX_PIPES: usize = 65_536;
const MAX_EVENTFDS: usize = 65_536;
const MAX_EPOLLS: usize = 65_536;
const MAX_PTYS: usize = 65_536;
const MAX_EPOLL_INTERESTS: usize = 1_000_000;
const MAX_OPEN_FILES: usize = 1_000_000;
const MAX_FD_TABLES: usize = 65_536;
const MAX_FDS_PER_TABLE: usize = MAX_FD_LIMIT as usize;

/// Error returned by VFS snapshot capture, restore, or `RVFS0001` decode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VfsSnapshotError {
    /// A captured `FdTable` or `Epoll` interest references a file kind or mount
    /// that cannot be snapshotted (fail-closed; never silently dropped).
    UnsupportedFileKind {
        kind: FileKind,
        fd: Option<u32>,
        detail: String,
    },
    /// Malformed, truncated, oversized, or internally inconsistent `RVFS0001` bytes.
    Corrupt(String),
    /// Underlying VFS / filesystem `Errno` encountered during capture or restore.
    Errno(Errno),
}

impl fmt::Display for VfsSnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFileKind { kind, fd, detail } => match fd {
                Some(fd) => write!(
                    f,
                    "unsupported file kind {} on fd {fd}: {detail}",
                    kind.raw()
                ),
                None => write!(f, "unsupported file kind {}: {detail}", kind.raw()),
            },
            Self::Corrupt(msg) => write!(f, "corrupt RVFS0001 snapshot: {msg}"),
            Self::Errno(e) => write!(f, "VFS snapshot errno: {e:?}"),
        }
    }
}

impl std::error::Error for VfsSnapshotError {}

impl From<Errno> for VfsSnapshotError {
    fn from(e: Errno) -> Self {
        Self::Errno(e)
    }
}

/// Captured mutable filesystem kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MountFsKind {
    TmpFs,
    MemFs,
}

/// Directory child entry inside a captured directory inode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirChildSnapshot {
    pub name: Vec<u8>,
    pub ino: u64,
}

/// Type-specific payload for a captured inode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InodePayload {
    Directory { children: Vec<DirChildSnapshot> },
    Regular { data: Vec<u8>, paged: bool },
    Symlink { target: Vec<u8> },
    Fifo,
    Special,
}

/// Snapshot of one live inode inside a captured `TmpFs`/`MemFs` mount.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InodeSnapshot {
    pub ino: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub atime_ns: u64,
    pub mtime_ns: u64,
    pub ctime_ns: u64,
    pub payload: InodePayload,
}

/// Snapshot of one mounted `TmpFs` or `MemFs` tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountSnapshot {
    pub mountpoint: String,
    pub fs_kind: MountFsKind,
    pub mount_flags: u32,
    pub max_bytes: Option<u64>,
    pub max_inodes: Option<u64>,
    pub root_ino: u64,
    pub inodes: Vec<InodeSnapshot>,
}

/// Snapshot of a single process/task [`FsContext`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsContextSnapshot {
    pub context_id: u32,
    pub cwd_path: String,
    pub root_path: String,
    pub umask: u32,
    pub ctty_pty_id: u64,
}

/// Snapshot of an anonymous or named-FIFO pipe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PipeSnapshot {
    pub capacity: u32,
    pub data: Vec<u8>,
    /// `Some((mount_idx, ino))` for a named FIFO on a captured mount; `None` for anonymous pipes.
    pub fifo_target: Option<(u32, u64)>,
    pub r_counter: u64,
    pub w_counter: u64,
}

/// Snapshot of an `eventfd` instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventFdSnapshot {
    pub counter: u64,
    pub semaphore: bool,
}

/// Snapshot of one interest registered on an `epoll` instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EpollInterestEntry {
    pub target_fd: u32,
    pub target_ofd_id: u32,
    pub events: u32,
    pub user_data: u64,
    pub disabled: bool,
}

/// Snapshot of an `epoll` instance and all of its registered interests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EpollSnapshot {
    pub interests: Vec<EpollInterestEntry>,
}

/// One queued record in a PTY's slave-side ready queue (`LineDiscipline::slave_ready`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PtySlaveRecordSnapshot {
    Line(Vec<u8>),
    Raw(Vec<u8>),
    Eof,
}

/// One undelivered PTY signal event (`PtySignalEvent`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PtySignalEventSnapshot {
    pub pty_index: u32,
    pub pgrp: i32,
    pub signo: i32,
}

/// Snapshot of one live Unix98 PTY in `PtyRegistry`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PtySnapshot {
    pub id: u64,
    pub index: u32,
    pub locked: bool,
    pub master_open: bool,
    pub hung_up: bool,
    pub pts_unpublished: bool,
    pub slave_ever_opened: bool,
    pub session: u32,
    pub fg_pgrp: i32,
    pub packet_mode: bool,
    pub pkt_status: u8,
    pub pts_mode: u32,
    pub pts_uid: u32,
    pub pts_gid: u32,
    pub termios: [u8; 36],
    pub winsize: [u8; 8],
    pub out_col: u64,
    pub canon_line: Vec<u8>,
    pub slave_ready: Vec<PtySlaveRecordSnapshot>,
    pub master_read_buf: Vec<u8>,
    pub pending_signals: Vec<PtySignalEventSnapshot>,
}

/// How a PTY slave open file description was originally opened.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PtySlaveOrigin {
    /// Opened via `/dev/pts/<index>`.
    PtsNode = 0,
    /// Opened via `/dev/tty` (controlling terminal alias).
    DevTty = 1,
    /// Opened via `TIOCGPTPEER` (no mount/dentry/inode pin).
    Peer = 2,
}

/// Target object referenced by a deduplicated [`OpenFileSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OpenFileTarget {
    /// Regular file, directory, or `O_PATH` symlink on a captured `TmpFs`/`MemFs` mount
    /// (works for both linked and unlinked-but-open inodes).
    MountInode {
        mount_idx: u32,
        ino: u64,
        file_kind: u16,
    },
    /// A still-linked file on the separately snapshotted image root.
    ImagePath { path: Vec<u8>, file_kind: u16 },
    /// Standard character/virtual device (`/dev/null`, `/dev/zero`, `/dev/full`,
    /// `/dev/random`, `/dev/urandom`).
    CharDev { path: String, char_dev_tag: u64 },
    /// Anonymous or named-FIFO pipe end.
    Pipe {
        pipe_idx: u32,
        backend_aux: u64,
        fifo_mount_inode: Option<(u32, u64)>,
    },
    /// `eventfd` instance.
    EventFd { eventfd_idx: u32 },
    /// `epoll` instance.
    Epoll { epoll_idx: u32 },
    /// Master end of a live Unix98 PTY in `VfsSnapshot::ptys`.
    PtyMaster { pty_idx: u32 },
    /// Slave end of a live Unix98 PTY in `VfsSnapshot::ptys`.
    PtySlave {
        pty_idx: u32,
        origin: PtySlaveOrigin,
    },
    /// Opaque per-file state owned by an external `FileOps` implementation.
    Opaque { file_kind: u16, data: Vec<u8> },
}

/// Snapshot of one deduplicated `OpenFileDescription`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenFileSnapshot {
    pub status_flags: u32,
    pub offset: u64,
    pub target: OpenFileTarget,
}

/// Single descriptor slot inside a captured [`FdTableSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FdEntrySnapshot {
    pub fd: u32,
    pub ofd_id: u32,
    pub fd_flags: u32,
}

/// Snapshot of one process's [`FdTable`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FdTableSnapshot {
    pub table_id: u32,
    pub nofile_limit: u32,
    pub entries: Vec<FdEntrySnapshot>,
}

/// Complete deterministic snapshot of mutable VFS state, `FsContext`s, `FdTable`s,
/// shared `OpenFileDescription`s, PTYs, and IPC objects.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VfsSnapshot {
    pub mounts: Vec<MountSnapshot>,
    pub fs_contexts: Vec<FsContextSnapshot>,
    pub pipes: Vec<PipeSnapshot>,
    pub eventfds: Vec<EventFdSnapshot>,
    pub epolls: Vec<EpollSnapshot>,
    pub pty_next_id: u64,
    pub ptys: Vec<PtySnapshot>,
    pub open_files: Vec<OpenFileSnapshot>,
    pub fd_tables: Vec<FdTableSnapshot>,
    /// Persisted `(mountpoint, FsId)` device numbers for all mounts present at capture time,
    /// so `st_dev` and `/proc/<pid>/maps` `major:minor` remain stable across restore.
    pub mount_devs: Vec<(String, u64)>,
}

/// Restored kernel handles produced by [`VfsSnapshot::restore`].
pub struct RestoredVfsState {
    pub fs_contexts: HashMap<u32, Handle<FsContext>>,
    pub fd_tables: HashMap<u32, Arc<FdTable>>,
    pub mounts: HashMap<String, Handle<Mount>>,
}
