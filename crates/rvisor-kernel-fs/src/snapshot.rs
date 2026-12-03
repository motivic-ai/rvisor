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

use core::fmt;
use core::sync::atomic::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{Dentry, FileDescription, FsContext, Inode, Mount};
use rvisor_kernel_table::{Handle, RegisteredThread, held_lock_count};

use crate::abi::{
    FD_CLOEXEC, MountFlags, NAME_MAX, OpenFlags, PATH_MAX, S_ALLPERMS, S_IFBLK, S_IFCHR, S_IFDIR,
    S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, file_type, is_chr, is_dir, is_fifo, is_reg,
    is_symlink,
};
use crate::devfs::{
    CHAR_DEV_FULL, CHAR_DEV_NULL, CHAR_DEV_RANDOM, CHAR_DEV_TTY, CHAR_DEV_URANDOM, CHAR_DEV_ZERO,
};
use crate::epoll::EpollEvent;
use crate::eventfd::EVENTFD_MAX_COUNTER;
use crate::fd_table::{FdTable, MAX_FD_LIMIT};
use crate::file::FileDescSpec;
use crate::fs::{CreateInodeSpec, Filesystem, FsId};
use crate::memfs::MemFs;
use crate::mount::PathHandle;
use crate::ops::{FileKind, MAX_FILE_KINDS};
use crate::pipe::{
    MAX_PIPE_CAPACITY, MIN_PIPE_CAPACITY, PIPE_END_BOTH, PIPE_END_READ, PIPE_END_WRITE,
};
use crate::pty::{
    CapturedPtyState, CapturedSlaveRecord, MAX_PENDING_SIGNAL_EVENTS, PTY_BUF_CAPACITY,
    PTY_CANON_LINE_MAX, PtySignalEvent, TIOCPKT_FLUSHREAD, TIOCPKT_FLUSHWRITE, Termios, Winsize,
};
use crate::tmpfs::{TmpFs, TmpFsConfig};
use crate::vfs::Vfs;
use crate::walk::LookupFlags;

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

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

impl VfsSnapshot {
    /// Capture all mutable `TmpFs`/`MemFs` mounts, the supplied `fs_contexts`, and
    /// `fd_tables` (deduplicating shared `OpenFileDescription`s and capturing all
    /// referenced pipes, `EventFd`s, and `Epoll` instances).
    ///
    /// Must be invoked with zero VFS locks held (`held_lock_count() == 0`).
    pub fn capture(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
    ) -> Result<Self, VfsSnapshotError> {
        Self::capture_filtered(vfs, thread, fs_contexts, fd_tables, |_, _, _| false)
    }

    /// Like [`Self::capture`], but skips any `(table_id, fd, file_handle)` for
    /// which `skip_fd` returns `true` (for example warden-managed console FDs or
    /// `/run/rvisor/*` guestfs FDs that are serialized by a companion state blob).
    pub fn capture_filtered(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        skip_fd: impl FnMut(u32, u32, Handle<FileDescription>) -> bool,
    ) -> Result<Self, VfsSnapshotError> {
        Self::capture_with_image_root(vfs, thread, fs_contexts, fd_tables, false, skip_fd)
    }

    /// Capture linked descriptors on an ExtentFs root when the caller also
    /// persists that root's contents. Other external mount types fail closed.
    pub fn capture_with_image_root(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        image_root: bool,
        skip_fd: impl FnMut(u32, u32, Handle<FileDescription>) -> bool,
    ) -> Result<Self, VfsSnapshotError> {
        Self::capture_with_options(
            vfs,
            thread,
            fs_contexts,
            fd_tables,
            image_root,
            &[],
            skip_fd,
        )
    }

    /// Capture VFS state with optional ExtentFs image root support and a list of
    /// live PTY ids whose master end is owned outside guest `fd_tables` (such as
    /// the warden's `--tty` console pty).
    pub fn capture_with_options(
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_contexts: &[(u32, Handle<FsContext>)],
        fd_tables: &[(u32, &FdTable)],
        image_root: bool,
        external_master_ptys: &[u64],
        mut skip_fd: impl FnMut(u32, u32, Handle<FileDescription>) -> bool,
    ) -> Result<Self, VfsSnapshotError> {
        assert_eq!(
            held_lock_count(),
            0,
            "VfsSnapshot::capture must be called with zero kernel locks held"
        );

        // 1. Discover and sort mutable `TmpFs` / `MemFs` mounts deterministically.
        let mut live_mounts = vfs.mounts().list_mounts(thread);
        live_mounts.retain(|m| m.fs_type == "tmpfs" || m.fs_type == "memfs");
        live_mounts.sort_by(|a, b| {
            let ka = (
                a.mountpoint != "/",
                a.mountpoint.bytes().filter(|&c| c == b'/').count(),
                a.mountpoint.as_str(),
            );
            let kb = (
                b.mountpoint != "/",
                b.mountpoint.bytes().filter(|&c| c == b'/').count(),
                b.mountpoint.as_str(),
            );
            ka.cmp(&kb)
        });

        let mut mount_handle_to_idx: HashMap<Handle<Mount>, u32> = HashMap::new();
        let mut fs_id_to_mount_idx: HashMap<u64, u32> = HashMap::new();
        let mut mount_filesystems: Vec<Arc<Filesystem>> = Vec::with_capacity(live_mounts.len());
        let mut mount_inodes: Vec<BTreeMap<u64, InodeSnapshot>> =
            Vec::with_capacity(live_mounts.len());
        struct MountHeader {
            mountpoint: String,
            fs_kind: MountFsKind,
            mount_flags: u32,
            max_bytes: Option<u64>,
            max_inodes: Option<u64>,
            root_ino: u64,
        }
        let mut mount_headers: Vec<MountHeader> = Vec::with_capacity(live_mounts.len());

        for info in &live_mounts {
            let Some(fs) = vfs.mounts().get_fs_for_thread(thread, info.mount) else {
                continue;
            };
            let idx_u32 = mount_filesystems.len() as u32;
            let fs_kind = if info.fs_type == "tmpfs" {
                MountFsKind::TmpFs
            } else {
                MountFsKind::MemFs
            };
            let (max_bytes, max_inodes) = fs.tmpfs_limits().unwrap_or((None, None));
            let root_ino = fs.read_inode_meta(fs.root_inode())?.ino;
            let captured_map = capture_fs_tree(vfs, thread, &fs)?;

            mount_handle_to_idx.insert(info.mount, idx_u32);
            fs_id_to_mount_idx.insert(fs.id().raw(), idx_u32);
            mount_filesystems.push(fs);
            mount_inodes.push(captured_map);
            mount_headers.push(MountHeader {
                mountpoint: info.mountpoint.clone(),
                fs_kind,
                mount_flags: info.flags.bits(),
                max_bytes,
                max_inodes,
                root_ino,
            });
        }

        // 2. Capture FsContexts in deterministic `context_id` order.
        let mut sorted_ctxs: Vec<(u32, Handle<FsContext>)> = fs_contexts.to_vec();
        sorted_ctxs.sort_by_key(|(id, _)| *id);
        let mut captured_ctxs = Vec::with_capacity(sorted_ctxs.len());
        let mut seen_ctx_ids = HashSet::new();
        for (ctx_id, ctx_h) in sorted_ctxs {
            if !seen_ctx_ids.insert(ctx_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FsContext id {ctx_id}"
                )));
            }
            let st = vfs.fs_contexts().snapshot(ctx_h)?;
            let root_path = vfs
                .mounts()
                .resolve_dentry_path(thread, st.root_mount, st.root_dentry)
                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
            let cwd_path = vfs
                .mounts()
                .resolve_dentry_path(thread, st.cwd_mount, st.cwd_dentry)
                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
            captured_ctxs.push(FsContextSnapshot {
                context_id: ctx_id,
                cwd_path,
                root_path,
                umask: st.umask,
                ctty_pty_id: st.ctty_pty_id,
            });
        }

        // 2b. Snapshot all live PTYs from `PtyRegistry` in deterministic `id` order.
        let (pty_next_id, mut captured_ptys) = vfs.pty_registry().snapshot_all(thread);
        let mut pty_id_to_idx: HashMap<u64, u32> = HashMap::with_capacity(captured_ptys.len());
        for (i, p) in captured_ptys.iter().enumerate() {
            pty_id_to_idx.insert(p.id, i as u32);
        }
        let mut pty_master_ofds = vec![0u32; captured_ptys.len()];
        let mut pty_slave_ofds = vec![0u32; captured_ptys.len()];

        // 3. Capture FdTables + deduplicated OpenFileDescriptions + IPC objects.
        let mut sorted_tables: Vec<(u32, &FdTable)> = fd_tables.to_vec();
        sorted_tables.sort_by_key(|(id, _)| *id);

        let mut ofd_handle_to_id: HashMap<Handle<FileDescription>, u32> = HashMap::new();
        let mut pipe_id_to_idx: HashMap<u64, u32> = HashMap::new();
        let mut efd_id_to_idx: HashMap<u64, u32> = HashMap::new();
        let mut epoll_id_to_idx: HashMap<u64, u32> = HashMap::new();

        let mut pipes: Vec<PipeSnapshot> = Vec::new();
        let mut eventfds: Vec<EventFdSnapshot> = Vec::new();
        let mut captured_epolls: Vec<u64> = Vec::new();
        let mut open_files: Vec<OpenFileSnapshot> = Vec::new();
        let mut captured_fd_tables: Vec<FdTableSnapshot> = Vec::with_capacity(sorted_tables.len());
        let mut seen_table_ids = HashSet::new();

        for (table_id, fd_table) in sorted_tables {
            if !seen_table_ids.insert(table_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FdTable id {table_id}"
                )));
            }
            let nofile_limit = fd_table.nofile_limit();
            let open_fds = fd_table.list_open_fds();
            let mut entries = Vec::with_capacity(open_fds.len());

            for (fd, fh) in open_fds {
                if skip_fd(table_id, fd, fh) {
                    continue;
                }
                let fd_flags = fd_table.get_fd_flags(fd).unwrap_or(0) & FD_CLOEXEC;
                let ofd_id = if let Some(&existing) = ofd_handle_to_id.get(&fh) {
                    existing
                } else {
                    let (meta, status_flags, offset, inflight_count) = {
                        let pin = thread.pin();
                        let meta = vfs
                            .file_table()
                            .meta_lockfree(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        let status_flags = vfs
                            .file_table()
                            .status_flags(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        let offset = vfs
                            .file_table()
                            .offset(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        let counts = vfs
                            .file_table()
                            .pin_counts(&pin, fh)
                            .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                        (meta, status_flags, offset, counts.inflight_count)
                    };

                    let kind = FileKind::from_raw(meta.kind);
                    if inflight_count != 0 {
                        return Err(VfsSnapshotError::UnsupportedFileKind {
                            kind,
                            fd: Some(fd),
                            detail: "open file description is in flight via SCM_RIGHTS".to_owned(),
                        });
                    }
                    let target = match kind {
                        FileKind::EXTENT_FILE | FileKind::DIRECTORY | FileKind::SYMLINK
                            if image_root && meta.mount == vfs.mounts().root_mount() =>
                        {
                            let fs = vfs
                                .mounts()
                                .get_fs_for_thread(thread, meta.mount)
                                .filter(|fs| fs.fs_type() == "extentfs")
                                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                            let components = fs.dentry_path_components(thread, meta.dentry)?;
                            let mut path = vec![b'/'];
                            for (i, component) in components.iter().rev().enumerate() {
                                if i != 0 {
                                    path.push(b'/');
                                }
                                path.extend(component);
                            }
                            let ctx = vfs.create_root_fs_context(thread, 0)?;
                            let found = vfs.lookup_path(thread, ctx, &path, LookupFlags::EMPTY);
                            vfs.unpin_fs_context(thread, ctx);
                            let linked = found.is_ok_and(|p| {
                                let same = p.mount == meta.mount && p.inode == meta.inode;
                                vfs.unpin_path(thread, p);
                                same
                            });
                            if !linked {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "image inode no longer reachable at its open path"
                                        .into(),
                                });
                            }
                            OpenFileTarget::ImagePath {
                                path,
                                file_kind: meta.kind,
                            }
                        }
                        FileKind::REGULAR | FileKind::DIRECTORY | FileKind::SYMLINK => {
                            let Some(&mount_idx) = mount_handle_to_idx.get(&meta.mount) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "open file is not on a captured TmpFs/MemFs mount"
                                        .to_owned(),
                                });
                            };
                            let fs = &mount_filesystems[mount_idx as usize];
                            let ino_meta = fs.read_inode_meta(meta.inode)?;
                            // If unlinked-but-open, the inode wasn't reached by the directory walk;
                            // capture it now so restore recreates and unlinks it with nlink == 0.
                            if let std::collections::btree_map::Entry::Vacant(e) =
                                mount_inodes[mount_idx as usize].entry(ino_meta.ino)
                            {
                                let snap =
                                    capture_single_inode(vfs, thread, fs, meta.inode, ino_meta)?;
                                e.insert(snap);
                            }
                            OpenFileTarget::MountInode {
                                mount_idx,
                                ino: ino_meta.ino,
                                file_kind: meta.kind,
                            }
                        }
                        FileKind::CHAR_DEV => {
                            if !is_supported_char_dev(meta.backend_id) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: format!(
                                        "unsupported character device tag {}",
                                        meta.backend_id
                                    ),
                                });
                            }
                            let path = if meta.mount.is_valid() && meta.dentry.is_valid() {
                                vfs.mounts()
                                    .resolve_dentry_path(thread, meta.mount, meta.dentry)
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                            OpenFileTarget::CharDev {
                                path,
                                char_dev_tag: meta.backend_id,
                            }
                        }
                        FileKind::PIPE => {
                            let pipe_idx = if let Some(&idx) = pipe_id_to_idx.get(&meta.backend_id)
                            {
                                idx
                            } else {
                                let pstate = vfs
                                    .pipe_store()
                                    .snapshot_pipe(meta.backend_id)
                                    .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                                let fifo_target = match pstate.fifo_key {
                                    None => None,
                                    Some((fs_id, ino)) => {
                                        let Some(&m_idx) = fs_id_to_mount_idx.get(&fs_id) else {
                                            return Err(VfsSnapshotError::UnsupportedFileKind {
                                                kind,
                                                fd: Some(fd),
                                                detail:
                                                    "open FIFO is not on a captured TmpFs/MemFs mount"
                                                        .to_owned(),
                                            });
                                        };
                                        // Ensure unlinked-but-open FIFO inode is also captured.
                                        if !mount_inodes[m_idx as usize].contains_key(&ino)
                                            && meta.inode.is_valid()
                                        {
                                            let fs = &mount_filesystems[m_idx as usize];
                                            let ino_meta = fs.read_inode_meta(meta.inode)?;
                                            let snap = capture_single_inode(
                                                vfs, thread, fs, meta.inode, ino_meta,
                                            )?;
                                            mount_inodes[m_idx as usize].insert(ino, snap);
                                        }
                                        Some((m_idx, ino))
                                    }
                                };
                                let idx = pipes.len() as u32;
                                pipes.push(PipeSnapshot {
                                    capacity: u32::try_from(pstate.capacity).map_err(|_| {
                                        VfsSnapshotError::Corrupt(
                                            "pipe capacity overflows u32".to_owned(),
                                        )
                                    })?,
                                    data: pstate.data,
                                    fifo_target,
                                    r_counter: pstate.r_counter,
                                    w_counter: pstate.w_counter,
                                });
                                pipe_id_to_idx.insert(meta.backend_id, idx);
                                idx
                            };
                            let fifo_mount_inode = if meta.mount.is_valid()
                                && meta.inode.is_valid()
                                && let Some(&m_idx) = mount_handle_to_idx.get(&meta.mount)
                            {
                                let fs = &mount_filesystems[m_idx as usize];
                                let ino_meta = fs.read_inode_meta(meta.inode)?;
                                if let std::collections::btree_map::Entry::Vacant(e) =
                                    mount_inodes[m_idx as usize].entry(ino_meta.ino)
                                {
                                    let snap = capture_single_inode(
                                        vfs, thread, fs, meta.inode, ino_meta,
                                    )?;
                                    e.insert(snap);
                                }
                                Some((m_idx, ino_meta.ino))
                            } else {
                                None
                            };
                            OpenFileTarget::Pipe {
                                pipe_idx,
                                backend_aux: meta.backend_aux,
                                fifo_mount_inode,
                            }
                        }
                        FileKind::EVENTFD => {
                            let eventfd_idx =
                                if let Some(&idx) = efd_id_to_idx.get(&meta.backend_id) {
                                    idx
                                } else {
                                    let (counter, semaphore) = vfs
                                        .eventfd_store()
                                        .snapshot_eventfd(meta.backend_id)
                                        .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
                                    let idx = eventfds.len() as u32;
                                    eventfds.push(EventFdSnapshot { counter, semaphore });
                                    efd_id_to_idx.insert(meta.backend_id, idx);
                                    idx
                                };
                            OpenFileTarget::EventFd { eventfd_idx }
                        }
                        FileKind::EPOLL => {
                            let epoll_idx =
                                if let Some(&idx) = epoll_id_to_idx.get(&meta.backend_id) {
                                    idx
                                } else {
                                    let idx = captured_epolls.len() as u32;
                                    captured_epolls.push(meta.backend_id);
                                    epoll_id_to_idx.insert(meta.backend_id, idx);
                                    idx
                                };
                            OpenFileTarget::Epoll { epoll_idx }
                        }
                        FileKind::PTY_MASTER => {
                            if status_flags.contains(OpenFlags::PATH) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "O_PATH PTY master descriptor is not supported"
                                        .to_owned(),
                                });
                            }
                            let Some(&pty_idx) = pty_id_to_idx.get(&meta.backend_id) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: format!(
                                        "PTY master references missing pty_id {}",
                                        meta.backend_id
                                    ),
                                });
                            };
                            pty_master_ofds[pty_idx as usize] =
                                pty_master_ofds[pty_idx as usize].saturating_add(1);
                            OpenFileTarget::PtyMaster { pty_idx }
                        }
                        FileKind::PTY_SLAVE => {
                            if status_flags.contains(OpenFlags::PATH) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: "O_PATH PTY slave descriptor is not supported"
                                        .to_owned(),
                                });
                            }
                            let Some(&pty_idx) = pty_id_to_idx.get(&meta.backend_id) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind,
                                    fd: Some(fd),
                                    detail: format!(
                                        "PTY slave references missing pty_id {}",
                                        meta.backend_id
                                    ),
                                });
                            };
                            let origin = if !meta.mount.is_valid() || !meta.inode.is_valid() {
                                PtySlaveOrigin::Peer
                            } else if let Some(fs) =
                                vfs.mounts().get_fs_for_thread(thread, meta.mount)
                                && let Ok(ino_meta) = fs.read_inode_meta(meta.inode)
                            {
                                if ino_meta.file_kind == FileKind::CHAR_DEV.raw()
                                    && ino_meta.backend_id == CHAR_DEV_TTY
                                {
                                    PtySlaveOrigin::DevTty
                                } else {
                                    // Preserve chmod/chown from an unlinked `/dev/pts/<n>` inode.
                                    if captured_ptys[pty_idx as usize].pts_unpublished
                                        && let Ok(st) = fs.stat_inode(meta.inode)
                                    {
                                        captured_ptys[pty_idx as usize].pts_mode =
                                            st.mode & S_ALLPERMS;
                                        captured_ptys[pty_idx as usize].pts_uid = st.uid;
                                        captured_ptys[pty_idx as usize].pts_gid = st.gid;
                                    }
                                    PtySlaveOrigin::PtsNode
                                }
                            } else {
                                PtySlaveOrigin::PtsNode
                            };
                            pty_slave_ofds[pty_idx as usize] =
                                pty_slave_ofds[pty_idx as usize].saturating_add(1);
                            OpenFileTarget::PtySlave { pty_idx, origin }
                        }
                        other => {
                            if status_flags.contains(OpenFlags::PATH) {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind: other,
                                    fd: Some(fd),
                                    detail: format!(
                                        "O_PATH descriptor for file kind {:?} is not supported",
                                        other
                                    ),
                                });
                            }
                            let Some(ops) = vfs.ops_registry().get(other) else {
                                return Err(VfsSnapshotError::UnsupportedFileKind {
                                    kind: other,
                                    fd: Some(fd),
                                    detail: format!("unsupported file kind {:?}", other),
                                });
                            };
                            let data = ops
                                .snapshot_capture(meta.backend_id, meta.backend_aux)
                                .map_err(|detail| VfsSnapshotError::UnsupportedFileKind {
                                    kind: other,
                                    fd: Some(fd),
                                    detail,
                                })?;
                            if data.is_empty() || data.len() > MAX_OPAQUE_FILE_DATA_LEN {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "captured file kind {} state length {} out of bounds",
                                    other.raw(),
                                    data.len()
                                )));
                            }
                            OpenFileTarget::Opaque {
                                file_kind: other.raw(),
                                data,
                            }
                        }
                    };

                    let new_ofd_id = open_files.len() as u32;
                    open_files.push(OpenFileSnapshot {
                        status_flags: status_flags.bits(),
                        offset,
                        target,
                    });
                    ofd_handle_to_id.insert(fh, new_ofd_id);
                    new_ofd_id
                };

                entries.push(FdEntrySnapshot {
                    fd,
                    ofd_id,
                    fd_flags,
                });
            }

            captured_fd_tables.push(FdTableSnapshot {
                table_id,
                nofile_limit,
                entries,
            });
        }

        // 4. Snapshot Epoll interests after all OFDs have been assigned IDs.
        let mut epolls = Vec::with_capacity(captured_epolls.len());
        for ep_id in captured_epolls {
            let raw_interests = vfs
                .epoll_registry()
                .snapshot_interests(ep_id)
                .ok_or(VfsSnapshotError::Errno(Errno::EBADF))?;
            let mut interests = Vec::with_capacity(raw_interests.len());
            for it in raw_interests {
                let Some(&target_ofd_id) = ofd_handle_to_id.get(&it.file) else {
                    return Err(VfsSnapshotError::UnsupportedFileKind {
                        kind: FileKind::EPOLL,
                        fd: Some(it.fd),
                        detail: "epoll interest target is not open in any captured FdTable"
                            .to_owned(),
                    });
                };
                interests.push(EpollInterestEntry {
                    target_fd: it.fd,
                    target_ofd_id,
                    events: it.events,
                    user_data: it.data,
                    disabled: it.disabled,
                });
            }
            epolls.push(EpollSnapshot { interests });
        }

        // 4b. Verify every live PTY's master/slave ownership is fully accounted for.
        let mut ptys = Vec::with_capacity(captured_ptys.len());
        for (i, p) in captured_ptys.into_iter().enumerate() {
            let is_external = external_master_ptys.contains(&p.id);
            let master_count = pty_master_ofds[i];
            let slave_count = pty_slave_ofds[i];
            if p.master_open {
                let expected_master = u32::from(!is_external);
                if master_count != expected_master {
                    return Err(VfsSnapshotError::UnsupportedFileKind {
                        kind: FileKind::PTY_MASTER,
                        fd: None,
                        detail: format!(
                            "live PTY {} (/dev/pts/{}) has uncaptured or duplicate master descriptor (captured {master_count}, expected {expected_master})",
                            p.id, p.index
                        ),
                    });
                }
            } else if master_count != 0 {
                return Err(VfsSnapshotError::UnsupportedFileKind {
                    kind: FileKind::PTY_MASTER,
                    fd: None,
                    detail: format!(
                        "closed PTY {} (/dev/pts/{}) still referenced by {master_count} master descriptor(s)",
                        p.id, p.index
                    ),
                });
            }
            if slave_count != p.slave_open_count {
                return Err(VfsSnapshotError::UnsupportedFileKind {
                    kind: FileKind::PTY_SLAVE,
                    fd: None,
                    detail: format!(
                        "live PTY {} (/dev/pts/{}) has uncaptured slave descriptors (captured {slave_count}, live {})",
                        p.id, p.index, p.slave_open_count
                    ),
                });
            }
            ptys.push(PtySnapshot {
                id: p.id,
                index: p.index,
                locked: p.locked,
                master_open: p.master_open,
                hung_up: p.hung_up,
                pts_unpublished: p.pts_unpublished,
                slave_ever_opened: p.slave_ever_opened,
                session: p.session,
                fg_pgrp: p.fg_pgrp,
                packet_mode: p.packet_mode,
                pkt_status: p.pkt_status,
                pts_mode: p.pts_mode & S_ALLPERMS,
                pts_uid: p.pts_uid,
                pts_gid: p.pts_gid,
                termios: p.termios.to_linux_bytes(),
                winsize: p.winsize.to_linux_bytes(),
                out_col: p.out_col as u64,
                canon_line: p.canon_line,
                slave_ready: p
                    .slave_ready
                    .into_iter()
                    .map(|rec| match rec {
                        CapturedSlaveRecord::Line(v) => PtySlaveRecordSnapshot::Line(v),
                        CapturedSlaveRecord::Raw(v) => PtySlaveRecordSnapshot::Raw(v),
                        CapturedSlaveRecord::Eof => PtySlaveRecordSnapshot::Eof,
                    })
                    .collect(),
                master_read_buf: p.master_read_buf,
                pending_signals: p
                    .pending_signals
                    .into_iter()
                    .map(|ev| PtySignalEventSnapshot {
                        pty_index: ev.pty_index,
                        pgrp: ev.pgrp,
                        signo: ev.signo,
                    })
                    .collect(),
            });
        }

        // 5. Finalize sorted mount snapshots.
        let mut mounts = Vec::with_capacity(mount_headers.len());
        for (hdr, ino_map) in mount_headers.into_iter().zip(mount_inodes) {
            mounts.push(MountSnapshot {
                mountpoint: hdr.mountpoint,
                fs_kind: hdr.fs_kind,
                mount_flags: hdr.mount_flags,
                max_bytes: hdr.max_bytes,
                max_inodes: hdr.max_inodes,
                root_ino: hdr.root_ino,
                inodes: ino_map.into_values().collect(),
            });
        }

        // 6. Record device numbers for all live mounts so `st_dev` survives restore.
        let mut mount_devs: Vec<(String, u64)> = vfs
            .mounts()
            .list_mounts(thread)
            .into_iter()
            .filter(|m| m.dev != 0)
            .map(|m| (m.mountpoint, m.dev))
            .collect();
        mount_devs.sort();

        Ok(Self {
            mounts,
            fs_contexts: captured_ctxs,
            pipes,
            eventfds,
            epolls,
            pty_next_id,
            ptys,
            open_files,
            fd_tables: captured_fd_tables,
            mount_devs,
        })
    }
}

fn is_supported_char_dev(tag: u64) -> bool {
    matches!(
        tag,
        CHAR_DEV_NULL | CHAR_DEV_ZERO | CHAR_DEV_FULL | CHAR_DEV_RANDOM | CHAR_DEV_URANDOM
    )
}

fn capture_fs_tree(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs: &Filesystem,
) -> Result<BTreeMap<u64, InodeSnapshot>, VfsSnapshotError> {
    let mut inodes: BTreeMap<u64, InodeSnapshot> = BTreeMap::new();
    let mut dir_queue: VecDeque<(Handle<Dentry>, u64)> = VecDeque::new();

    let root_d = fs.root_dentry();
    let root_i = fs.root_inode();
    let root_meta = fs.read_inode_meta(root_i)?;
    inodes.insert(
        root_meta.ino,
        InodeSnapshot {
            ino: root_meta.ino,
            mode: root_meta.mode,
            uid: root_meta.uid,
            gid: root_meta.gid,
            rdev: root_meta.rdev,
            atime_ns: root_meta.atime_ns,
            mtime_ns: root_meta.mtime_ns,
            ctime_ns: root_meta.ctime_ns,
            payload: InodePayload::Directory {
                children: Vec::new(),
            },
        },
    );
    dir_queue.push_back((root_d, root_meta.ino));

    while let Some((dir_dentry, dir_ino)) = dir_queue.pop_front() {
        let mut raw_children = fs.list_children_dentries(thread, dir_dentry)?;
        raw_children.sort_by(|a, b| a.0.cmp(&b.0));

        let mut dir_children = Vec::with_capacity(raw_children.len());
        for (name, child_dentry, child_inode) in raw_children {
            let meta = fs.read_inode_meta(child_inode)?;
            dir_children.push(DirChildSnapshot {
                name,
                ino: meta.ino,
            });
            if let std::collections::btree_map::Entry::Vacant(e) = inodes.entry(meta.ino) {
                let snap = capture_single_inode(vfs, thread, fs, child_inode, meta)?;
                let is_directory = matches!(snap.payload, InodePayload::Directory { .. });
                e.insert(snap);
                if is_directory {
                    dir_queue.push_back((child_dentry, meta.ino));
                }
            }
        }

        if let Some(dir_snap) = inodes.get_mut(&dir_ino)
            && let InodePayload::Directory { children } = &mut dir_snap.payload
        {
            *children = dir_children;
        }
    }

    Ok(inodes)
}

fn capture_single_inode(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs: &Filesystem,
    inode: Handle<Inode>,
    meta: crate::fs::InodeMeta,
) -> Result<InodeSnapshot, VfsSnapshotError> {
    let payload = if is_dir(meta.mode) {
        InodePayload::Directory {
            children: Vec::new(),
        }
    } else if is_reg(meta.mode) {
        let (data, paged) = vfs.mem_store().snapshot_file_bytes(meta.backend_id)?;
        InodePayload::Regular { data, paged }
    } else if is_symlink(meta.mode) {
        let target = fs.readlink_inode(thread, inode)?;
        InodePayload::Symlink { target }
    } else if is_fifo(meta.mode) {
        InodePayload::Fifo
    } else {
        InodePayload::Special
    };

    Ok(InodeSnapshot {
        ino: meta.ino,
        mode: meta.mode,
        uid: meta.uid,
        gid: meta.gid,
        rdev: meta.rdev,
        atime_ns: meta.atime_ns,
        mtime_ns: meta.mtime_ns,
        ctime_ns: meta.ctime_ns,
        payload,
    })
}

// ---------------------------------------------------------------------------
// Restore
// ---------------------------------------------------------------------------

struct RestoredMount {
    mount: Handle<Mount>,
    fs: Arc<Filesystem>,
    /// Original snapshot `ino` -> `(representative dentry, restored inode handle)`.
    ino_map: HashMap<u64, (Handle<Dentry>, Handle<Inode>)>,
}

struct PendingUnlink {
    fs: Arc<Filesystem>,
    name: Vec<u8>,
    is_dir: bool,
}

/// RAII rollback guard for `MemFileStore` buffers (and any promoted F3 `FileContent`
/// frames) allocated while building a single mount in `restore_mount_fs`.
struct BufferRollbackGuard<'a> {
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    backend_ids: Vec<u64>,
    armed: bool,
}

impl<'a> BufferRollbackGuard<'a> {
    fn new(vfs: &'a Vfs, thread: &'a RegisteredThread) -> Self {
        Self {
            vfs,
            thread,
            backend_ids: Vec::new(),
            armed: true,
        }
    }

    fn disarm_into_ids(mut self) -> Vec<u64> {
        self.armed = false;
        core::mem::take(&mut self.backend_ids)
    }
}

impl Drop for BufferRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for backend_id in self.backend_ids.drain(..) {
            let _ = self.vfs.mem_store().remove_buffer(self.thread, backend_id);
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "BufferRollbackGuard drop must leave zero kernel locks held"
        );
    }
}

/// RAII rollback guard for `VfsSnapshot::restore`: on any mid-restore error, releases
/// all partially-restored `FsContext`s, `FdTable`s, `OpenFileDescription`s (dropping
/// builder pins), pipes, `EventFd`s, `Epoll`s, temporary root context, child mounts,
/// and `MemFileStore` / F3 `FileContent` buffers with zero leaked frames or locks.
struct RestoreRollbackGuard<'a> {
    vfs: &'a Arc<Vfs>,
    thread: &'a RegisteredThread,
    restored_mounts: Vec<RestoredMount>,
    mount_by_path: HashMap<String, Handle<Mount>>,
    allocated_buffers: Vec<u64>,
    temp_root_ctx: Option<Handle<FsContext>>,
    restored_pipe_ids: Vec<u64>,
    restored_efd_ids: Vec<u64>,
    restored_epoll_ids: Vec<u64>,
    restored_pty_ids: Vec<u64>,
    restored_ofds: Vec<Handle<FileDescription>>,
    fd_tables: HashMap<u32, Arc<FdTable>>,
    fs_contexts: HashMap<u32, Handle<FsContext>>,
    armed: bool,
}

impl<'a> RestoreRollbackGuard<'a> {
    fn new(vfs: &'a Arc<Vfs>, thread: &'a RegisteredThread, snap: &VfsSnapshot) -> Self {
        Self {
            vfs,
            thread,
            restored_mounts: Vec::with_capacity(snap.mounts.len()),
            mount_by_path: HashMap::with_capacity(snap.mounts.len()),
            allocated_buffers: Vec::new(),
            temp_root_ctx: None,
            restored_pipe_ids: Vec::with_capacity(snap.pipes.len()),
            restored_efd_ids: Vec::with_capacity(snap.eventfds.len()),
            restored_epoll_ids: Vec::with_capacity(snap.epolls.len()),
            restored_pty_ids: Vec::with_capacity(snap.ptys.len()),
            restored_ofds: Vec::with_capacity(snap.open_files.len()),
            fd_tables: HashMap::with_capacity(snap.fd_tables.len()),
            fs_contexts: HashMap::with_capacity(snap.fs_contexts.len()),
            armed: true,
        }
    }

    fn finish(mut self) -> RestoredVfsState {
        if let Some(ctx) = self.temp_root_ctx.take() {
            self.vfs.unpin_fs_context(self.thread, ctx);
        }
        self.armed = false;
        RestoredVfsState {
            fs_contexts: core::mem::take(&mut self.fs_contexts),
            fd_tables: core::mem::take(&mut self.fd_tables),
            mounts: core::mem::take(&mut self.mount_by_path),
        }
    }
}

impl Drop for RestoreRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for (_, ctx_h) in self.fs_contexts.drain() {
            self.vfs.unpin_fs_context(self.thread, ctx_h);
        }
        for (_, tbl) in self.fd_tables.drain() {
            self.vfs.close_all_fds(self.thread, &tbl);
        }
        for fh in self.restored_ofds.drain(..) {
            self.vfs.file_table().unpin_and_release(
                self.thread,
                self.vfs.mounts(),
                self.vfs.ops_registry(),
                fh,
            );
        }
        for ep_id in self.restored_epoll_ids.drain(..) {
            self.vfs
                .epoll_registry()
                .release_instance(ep_id, self.thread);
        }
        for efd_id in self.restored_efd_ids.drain(..) {
            self.vfs.eventfd_store().destroy(efd_id, self.thread);
        }
        for pipe_id in self.restored_pipe_ids.drain(..) {
            self.vfs.pipe_store().destroy_pipe(pipe_id, self.thread);
        }
        for pty_id in self.restored_pty_ids.drain(..) {
            self.vfs.pty_registry().rollback_pty(pty_id, self.thread);
        }
        if let Some(ctx) = self.temp_root_ctx.take() {
            self.vfs.unpin_fs_context(self.thread, ctx);
        }
        for rm in self.restored_mounts.drain(..).rev() {
            let _ = self.vfs.mounts().umount(self.thread, rm.mount);
        }
        for backend_id in self.allocated_buffers.drain(..) {
            let _ = self.vfs.mem_store().remove_buffer(self.thread, backend_id);
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "RestoreRollbackGuard drop must leave zero kernel locks held"
        );
    }
}

impl VfsSnapshot {
    /// Restore this snapshot into `vfs`.
    ///
    /// Mounts captured `TmpFs`/`MemFs` trees, recreates all inodes (including hard links,
    /// F3 paged files, and unlinked-but-open inodes), restores deduplicated
    /// `OpenFileDescription`s, pipes, `EventFd`s, `Epoll` interests, `FdTable`s, and
    /// `FsContext`s.
    ///
    /// Must be invoked with zero VFS locks held (`held_lock_count() == 0`).
    pub fn restore(
        &self,
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
    ) -> Result<RestoredVfsState, VfsSnapshotError> {
        self.restore_with_post_root(vfs, thread, |_, _| Ok(()))
    }

    /// Like [`Self::restore`], invoking `after_root` immediately after the `/`
    /// mount is attached and before child mounts (such as `/dev/shm` and `/tmp`),
    /// `CharDev` lookups, and `FsContext` path lookups run.
    ///
    /// This lets the warden mount virtual filesystems (`/dev`, `/dev/pts`, `/proc`,
    /// `/sys`, `/sys/fs/cgroup`, `/run/rvisor`) onto the restored `/` root before
    /// `/dev/shm` is mounted over `/dev/shm` and `/dev/null` FDs are re-resolved.
    pub fn restore_with_post_root(
        &self,
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        after_root: impl FnOnce(&Arc<Vfs>, &RegisteredThread) -> Result<(), VfsSnapshotError>,
    ) -> Result<RestoredVfsState, VfsSnapshotError> {
        self.restore_with_mount_hooks(vfs, thread, after_root, |_, _, _| Ok(()))
    }

    /// Like [`Self::restore_with_post_root`], additionally invoking `before_objects`
    /// after all snapshot mounts are attached and before `FsContext`s and `FdTable`s
    /// are restored.
    pub fn restore_with_mount_hooks(
        &self,
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        after_root: impl FnOnce(&Arc<Vfs>, &RegisteredThread) -> Result<(), VfsSnapshotError>,
        before_objects: impl FnOnce(
            &Arc<Vfs>,
            &RegisteredThread,
            Handle<FsContext>,
        ) -> Result<(), VfsSnapshotError>,
    ) -> Result<RestoredVfsState, VfsSnapshotError> {
        assert_eq!(
            held_lock_count(),
            0,
            "VfsSnapshot::restore must be called with zero kernel locks held"
        );
        self.validate()?;

        let mut guard = RestoreRollbackGuard::new(vfs, thread, self);
        let mut pending_unlinks: Vec<PendingUnlink> = Vec::new();
        let mut after_root = Some(after_root);

        // 1. Restore mounts & inode graphs (holding unlinked-but-open temp names until OFDs pin them).
        for mount_snap in &self.mounts {
            let (fs, ino_map, mut unlinks, backend_ids) =
                restore_mount_fs(vfs, thread, mount_snap)?;
            guard.allocated_buffers.extend(backend_ids);
            pending_unlinks.append(&mut unlinks);

            let mount_h = if mount_snap.mountpoint == "/" {
                if vfs.mounts().root_mount().is_valid() {
                    return Err(VfsSnapshotError::Errno(Errno::EBUSY));
                }
                let h =
                    vfs.mount_root(thread, Arc::clone(&fs), MountFlags(mount_snap.mount_flags))?;
                if let Some(hook) = after_root.take() {
                    hook(vfs, thread)?;
                }
                h
            } else {
                if let Some(hook) = after_root.take() {
                    hook(vfs, thread)?;
                }
                let root_ctx = match guard.temp_root_ctx {
                    Some(c) => c,
                    None => {
                        let c = vfs.create_root_fs_context(thread, 0)?;
                        guard.temp_root_ctx = Some(c);
                        c
                    }
                };
                ensure_mountpoint_dir(vfs, thread, root_ctx, &mount_snap.mountpoint)?;
                vfs.mount_at(
                    thread,
                    root_ctx,
                    mount_snap.mountpoint.as_bytes(),
                    Arc::clone(&fs),
                    MountFlags(mount_snap.mount_flags),
                )?
            };

            guard
                .mount_by_path
                .insert(mount_snap.mountpoint.clone(), mount_h);
            guard.restored_mounts.push(RestoredMount {
                mount: mount_h,
                fs,
                ino_map,
            });
        }
        if let Some(hook) = after_root.take() {
            hook(vfs, thread)?;
        }

        // Ensure we have a temporary root FsContext if needed for path lookups.
        if guard.temp_root_ctx.is_none() && vfs.mounts().root_mount().is_valid() {
            guard.temp_root_ctx = Some(vfs.create_root_fs_context(thread, 0)?);
        }

        if let Some(root_ctx) = guard.temp_root_ctx {
            before_objects(vfs, thread, root_ctx)?;
        }

        // Restore persisted `FsId` device numbers onto all matching live mounts
        // (including `/`, `/dev`, `/tmp`, `/dev/shm`, `ExtentFs`, and mounted volumes)
        // so `st_dev` and `/proc/<pid>/maps` `major:minor` stay stable across restore.
        self.apply_mount_devs(vfs, thread);

        self.restore_objects(&mut guard, pending_unlinks)?;
        Ok(guard.finish())
    }

    fn apply_mount_devs(&self, vfs: &Vfs, thread: &RegisteredThread) {
        if self.mount_devs.is_empty() {
            return;
        }
        let mut dev_by_path: HashMap<&str, u64> = HashMap::with_capacity(self.mount_devs.len());
        let mut claimed: HashSet<u64> = HashSet::with_capacity(self.mount_devs.len());
        let mut max_dev = 0u64;
        for (path, dev) in &self.mount_devs {
            if *dev == 0 || *dev == u64::MAX {
                continue;
            }
            dev_by_path.insert(path.as_str(), *dev);
            claimed.insert(*dev);
            max_dev = max_dev.max(*dev);
        }
        if max_dev != 0 {
            FsId::reserve_at_least(FsId(max_dev));
        }
        for m in vfs.mounts().list_mounts(thread) {
            let Some(fs) = vfs.mounts().get_fs_for_thread(thread, m.mount) else {
                continue;
            };
            if let Some(&dev) = dev_by_path.get(m.mountpoint.as_str()) {
                fs.set_id(FsId(dev));
            } else if claimed.contains(&fs.id().0) {
                // Reassign any uncaptured live mount whose auto-assigned FsId collides
                // with a restored mount's claimed FsId so every live mount keeps a unique st_dev.
                let fresh = FsId::next();
                fs.set_id(fresh);
                claimed.insert(fresh.0);
            }
        }
    }

    fn restore_objects(
        &self,
        guard: &mut RestoreRollbackGuard<'_>,
        pending_unlinks: Vec<PendingUnlink>,
    ) -> Result<(), VfsSnapshotError> {
        let vfs = guard.vfs;
        let thread = guard.thread;

        // 2. Restore Pipes with exact open reader/writer end counts derived from open_files.
        let mut pipe_counts: Vec<(u32, u32)> = vec![(0, 0); self.pipes.len()];
        for ofd in &self.open_files {
            if let OpenFileTarget::Pipe {
                pipe_idx,
                backend_aux,
                ..
            } = ofd.target
            {
                let end = backend_aux & 3;
                let entry = &mut pipe_counts[pipe_idx as usize];
                if end != PIPE_END_WRITE {
                    entry.0 = entry.0.saturating_add(1);
                }
                if end != PIPE_END_READ {
                    entry.1 = entry.1.saturating_add(1);
                }
            }
        }

        for (i, psnap) in self.pipes.iter().enumerate() {
            let (readers, writers) = pipe_counts[i];
            if readers == 0 && writers == 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pipe {i} has zero open reader/writer file descriptions"
                )));
            }
            let fifo_key = match psnap.fifo_target {
                None => None,
                Some((m_idx, orig_ino)) => {
                    let rm = &guard.restored_mounts[m_idx as usize];
                    let &(_, inode_h) = rm.ino_map.get(&orig_ino).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!(
                            "missing FIFO inode {orig_ino} on mount {m_idx}"
                        ))
                    })?;
                    let new_ino = rm.fs.read_inode_meta(inode_h)?.ino;
                    Some((rm.fs.id().raw(), new_ino))
                }
            };
            let new_id = vfs.pipe_store().restore_pipe(
                thread,
                psnap.capacity as usize,
                &psnap.data,
                fifo_key,
                readers,
                writers,
                psnap.r_counter,
                psnap.w_counter,
            )?;
            guard.restored_pipe_ids.push(new_id);
        }

        // 3. Restore EventFds.
        for esnap in &self.eventfds {
            let id = vfs
                .eventfd_store()
                .restore(thread, esnap.counter, esnap.semaphore)?;
            guard.restored_efd_ids.push(id);
        }

        // 4. Create empty Epoll instances (interests are wired after OFDs exist).
        for _ in &self.epolls {
            let id = vfs.epoll_registry().create(thread)?;
            guard.restored_epoll_ids.push(id);
        }

        // 4b. Restore live PTYs with their exact ids and `/dev/pts/<index>` numbers.
        let mut min_next_id = self.pty_next_id.max(1);
        for ctx in &self.fs_contexts {
            if ctx.ctty_pty_id != 0 {
                let next = ctx
                    .ctty_pty_id
                    .checked_add(1)
                    .ok_or(VfsSnapshotError::Errno(Errno::ENOSPC))?;
                min_next_id = min_next_id.max(next);
            }
        }
        for psnap in &self.ptys {
            let next = psnap
                .id
                .checked_add(1)
                .ok_or(VfsSnapshotError::Errno(Errno::ENOSPC))?;
            min_next_id = min_next_id.max(next);
            let state = CapturedPtyState {
                id: psnap.id,
                index: psnap.index,
                locked: psnap.locked,
                master_open: psnap.master_open,
                hung_up: psnap.hung_up,
                pts_unpublished: psnap.pts_unpublished,
                slave_open_count: 0,
                slave_ever_opened: psnap.slave_ever_opened,
                session: psnap.session,
                fg_pgrp: psnap.fg_pgrp,
                packet_mode: psnap.packet_mode,
                pkt_status: psnap.pkt_status,
                pts_mode: psnap.pts_mode & S_ALLPERMS,
                pts_uid: psnap.pts_uid,
                pts_gid: psnap.pts_gid,
                termios: Termios::from_linux_bytes(&psnap.termios),
                winsize: Winsize::from_linux_bytes(&psnap.winsize),
                out_col: psnap.out_col as usize,
                canon_line: psnap.canon_line.clone(),
                slave_ready: psnap
                    .slave_ready
                    .iter()
                    .map(|rec| match rec {
                        PtySlaveRecordSnapshot::Line(v) => CapturedSlaveRecord::Line(v.clone()),
                        PtySlaveRecordSnapshot::Raw(v) => CapturedSlaveRecord::Raw(v.clone()),
                        PtySlaveRecordSnapshot::Eof => CapturedSlaveRecord::Eof,
                    })
                    .collect(),
                master_read_buf: psnap.master_read_buf.clone(),
                pending_signals: psnap
                    .pending_signals
                    .iter()
                    .map(|ev| PtySignalEvent {
                        pty_index: ev.pty_index,
                        pgrp: ev.pgrp,
                        signo: ev.signo,
                    })
                    .collect(),
            };
            vfs.pty_registry().restore_pty(thread, state)?;
            guard.restored_pty_ids.push(psnap.id);
        }
        vfs.pty_registry().advance_next_id(min_next_id);

        // 5. Restore deduplicated OpenFileDescriptions (each starts with external_pins = 1).
        for ofd in &self.open_files {
            let flags = OpenFlags::from_bits(ofd.status_flags);
            if let OpenFileTarget::ImagePath { path, file_kind } = &ofd.target {
                let ctx = guard
                    .temp_root_ctx
                    .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                let p = vfs.lookup_path(thread, ctx, path, LookupFlags::EMPTY)?;
                let matches = p.mount == vfs.mounts().root_mount()
                    && vfs
                        .mounts()
                        .get_fs_for_thread(thread, p.mount)
                        .filter(|fs| fs.fs_type() == "extentfs")
                        .and_then(|fs| fs.read_inode_meta(p.inode).ok())
                        .is_some_and(|m| m.file_kind == *file_kind);
                if !matches {
                    vfs.unpin_path(thread, p);
                    return Err(VfsSnapshotError::Corrupt(
                        "image descriptor target changed".into(),
                    ));
                }
                let fh = vfs
                    .open_pinned_path(thread, ctx, p, OpenFlags::from_bits(flags.status_bits()))?
                    .0;
                if let Some(offset) = vfs.file_table().offset_atomic(&thread.pin(), fh) {
                    offset.store(ofd.offset, Ordering::Release);
                }
                guard.restored_ofds.push(fh);
                continue;
            }
            let (spec, pinned_path, attached_pty_slave) = match &ofd.target {
                OpenFileTarget::ImagePath { .. } => unreachable!("image opened above"),
                OpenFileTarget::MountInode {
                    mount_idx,
                    ino,
                    file_kind,
                } => {
                    let rm = &guard.restored_mounts[*mount_idx as usize];
                    let &(dentry_h, inode_h) = rm.ino_map.get(ino).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!(
                            "missing inode {ino} on mount {mount_idx}"
                        ))
                    })?;
                    let ino_meta = rm.fs.read_inode_meta(inode_h)?;
                    let pinned = vfs
                        .mounts()
                        .pin_path(
                            thread,
                            PathHandle {
                                mount: rm.mount,
                                dentry: dentry_h,
                                inode: inode_h,
                            },
                        )
                        .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                    let spec = FileDescSpec {
                        kind: FileKind::from_raw(*file_kind),
                        flags,
                        mount: pinned.mount,
                        dentry: pinned.dentry,
                        inode: pinned.inode,
                        backend_id: ino_meta.backend_id,
                        backend_aux: 0,
                    };
                    (spec, Some(pinned), None)
                }
                OpenFileTarget::CharDev { path, char_dev_tag } => {
                    let mut mount = Handle::INVALID;
                    let mut dentry = Handle::INVALID;
                    let mut inode = Handle::INVALID;
                    let mut pinned_opt = None;
                    if !path.is_empty()
                        && let Some(ctx) = guard.temp_root_ctx
                        && let Ok(pinned) = vfs.lookup_path(
                            thread,
                            ctx,
                            path.as_bytes(),
                            LookupFlags::FOLLOW_LAST_SYMLINK,
                        )
                    {
                        let ok = vfs
                            .mounts()
                            .get_fs_for_thread(thread, pinned.mount)
                            .and_then(|fs| fs.read_inode_meta(pinned.inode).ok())
                            .is_some_and(|m| is_chr(m.mode));
                        if ok {
                            mount = pinned.mount;
                            dentry = pinned.dentry;
                            inode = pinned.inode;
                            pinned_opt = Some(pinned);
                        } else {
                            vfs.unpin_path(thread, pinned);
                        }
                    }
                    let spec = FileDescSpec {
                        kind: FileKind::CHAR_DEV,
                        flags,
                        mount,
                        dentry,
                        inode,
                        backend_id: *char_dev_tag,
                        backend_aux: 0,
                    };
                    (spec, pinned_opt, None)
                }
                OpenFileTarget::Pipe {
                    pipe_idx,
                    backend_aux,
                    fifo_mount_inode,
                } => {
                    let (mount, dentry, inode, pinned_opt) = match fifo_mount_inode {
                        Some((m_idx, ino)) => {
                            let rm = &guard.restored_mounts[*m_idx as usize];
                            let &(dentry_h, inode_h) = rm.ino_map.get(ino).ok_or_else(|| {
                                VfsSnapshotError::Corrupt(format!(
                                    "missing FIFO inode {ino} on mount {m_idx}"
                                ))
                            })?;
                            let pinned = vfs
                                .mounts()
                                .pin_path(
                                    thread,
                                    PathHandle {
                                        mount: rm.mount,
                                        dentry: dentry_h,
                                        inode: inode_h,
                                    },
                                )
                                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
                            (pinned.mount, pinned.dentry, pinned.inode, Some(pinned))
                        }
                        None => (Handle::INVALID, Handle::INVALID, Handle::INVALID, None),
                    };
                    let spec = FileDescSpec {
                        kind: FileKind::PIPE,
                        flags,
                        mount,
                        dentry,
                        inode,
                        backend_id: guard.restored_pipe_ids[*pipe_idx as usize],
                        backend_aux: *backend_aux,
                    };
                    (spec, pinned_opt, None)
                }
                OpenFileTarget::EventFd { eventfd_idx } => (
                    FileDescSpec {
                        kind: FileKind::EVENTFD,
                        flags,
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id: guard.restored_efd_ids[*eventfd_idx as usize],
                        backend_aux: 0,
                    },
                    None,
                    None,
                ),
                OpenFileTarget::Epoll { epoll_idx } => (
                    FileDescSpec {
                        kind: FileKind::EPOLL,
                        flags,
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id: guard.restored_epoll_ids[*epoll_idx as usize],
                        backend_aux: 0,
                    },
                    None,
                    None,
                ),
                OpenFileTarget::PtyMaster { pty_idx } => {
                    let psnap = &self.ptys[*pty_idx as usize];
                    let pinned = vfs.try_pin_ptmx(thread);
                    let (mount, dentry, inode) = match pinned {
                        Some(ref p) => (p.mount, p.dentry, p.inode),
                        None => (Handle::INVALID, Handle::INVALID, Handle::INVALID),
                    };
                    (
                        FileDescSpec {
                            kind: FileKind::PTY_MASTER,
                            flags,
                            mount,
                            dentry,
                            inode,
                            backend_id: psnap.id,
                            backend_aux: psnap.index as u64,
                        },
                        pinned,
                        None,
                    )
                }
                OpenFileTarget::PtySlave { pty_idx, origin } => {
                    let psnap = &self.ptys[*pty_idx as usize];
                    let pinned = match (origin, guard.temp_root_ctx) {
                        (PtySlaveOrigin::PtsNode, Some(rctx)) => {
                            let path = format!("/dev/pts/{}", psnap.index);
                            vfs.lookup_path(
                                thread,
                                rctx,
                                path.as_bytes(),
                                LookupFlags::FOLLOW_LAST_SYMLINK,
                            )
                            .ok()
                            .and_then(|p| {
                                let ok = vfs
                                    .mounts()
                                    .get_fs_for_thread(thread, p.mount)
                                    .and_then(|fs| fs.read_inode_meta(p.inode).ok())
                                    .is_some_and(|m| {
                                        m.file_kind == FileKind::PTY_SLAVE.raw()
                                            && m.backend_id == psnap.id
                                    });
                                if ok {
                                    Some(p)
                                } else {
                                    vfs.unpin_path(thread, p);
                                    None
                                }
                            })
                        }
                        (PtySlaveOrigin::DevTty, Some(rctx)) => vfs
                            .lookup_path(
                                thread,
                                rctx,
                                b"/dev/tty",
                                LookupFlags::FOLLOW_LAST_SYMLINK,
                            )
                            .ok()
                            .and_then(|p| {
                                let ok = vfs
                                    .mounts()
                                    .get_fs_for_thread(thread, p.mount)
                                    .and_then(|fs| fs.read_inode_meta(p.inode).ok())
                                    .is_some_and(|m| {
                                        m.file_kind == FileKind::CHAR_DEV.raw()
                                            && m.backend_id == CHAR_DEV_TTY
                                    });
                                if ok {
                                    Some(p)
                                } else {
                                    vfs.unpin_path(thread, p);
                                    None
                                }
                            }),
                        _ => None,
                    };
                    if let Err(e) = vfs.pty_registry().attach_restored_slave(psnap.id) {
                        if let Some(p) = pinned {
                            vfs.unpin_path(thread, p);
                        }
                        return Err(e.into());
                    }
                    let (mount, dentry, inode) = match pinned {
                        Some(ref p) => (p.mount, p.dentry, p.inode),
                        None => (Handle::INVALID, Handle::INVALID, Handle::INVALID),
                    };
                    (
                        FileDescSpec {
                            kind: FileKind::PTY_SLAVE,
                            flags,
                            mount,
                            dentry,
                            inode,
                            backend_id: psnap.id,
                            backend_aux: psnap.index as u64,
                        },
                        pinned,
                        Some(psnap.id),
                    )
                }
                OpenFileTarget::Opaque { file_kind, data } => {
                    let kind = FileKind::from_raw(*file_kind);
                    let Some(ops) = vfs.ops_registry().get(kind) else {
                        return Err(VfsSnapshotError::UnsupportedFileKind {
                            kind,
                            fd: None,
                            detail: format!("no FileOps registered for file kind {}", kind.raw()),
                        });
                    };
                    let (backend_id, backend_aux) = ops
                        .snapshot_restore(thread, data)
                        .map_err(VfsSnapshotError::Corrupt)?;
                    let spec = FileDescSpec {
                        kind,
                        flags,
                        mount: Handle::INVALID,
                        dentry: Handle::INVALID,
                        inode: Handle::INVALID,
                        backend_id,
                        backend_aux,
                    };
                    match vfs.file_table().alloc(thread, spec) {
                        Ok(fh) => {
                            {
                                let pin = thread.pin();
                                if let Some(off) = vfs.file_table().offset_atomic(&pin, fh) {
                                    off.store(ofd.offset, Ordering::Release);
                                }
                            }
                            guard.restored_ofds.push(fh);
                            ops.snapshot_restored(thread, fh, backend_id, backend_aux);
                            continue;
                        }
                        Err(e) => {
                            ops.abort_open(thread, backend_id, backend_aux);
                            return Err(e.into());
                        }
                    }
                }
            };

            let fh = match vfs.file_table().alloc(thread, spec) {
                Ok(fh) => fh,
                Err(e) => {
                    if let Some(pty_id) = attached_pty_slave {
                        vfs.pty_registry().detach_restored_slave(pty_id);
                    }
                    if let Some(p) = pinned_path {
                        vfs.unpin_path(thread, p);
                    }
                    return Err(e.into());
                }
            };
            {
                let pin = thread.pin();
                if let Some(off) = vfs.file_table().offset_atomic(&pin, fh) {
                    off.store(ofd.offset, Ordering::Release);
                }
            }
            guard.restored_ofds.push(fh);
        }

        // 6. Remove temporary names for unlinked-but-open inodes (now pinned by their OFDs so nlink == 0).
        for u in pending_unlinks {
            if u.is_dir {
                u.fs.rmdir(thread, u.fs.root_dentry(), &u.name)?;
            } else {
                u.fs.unlink(thread, u.fs.root_dentry(), &u.name)?;
            }
        }

        // 7. Re-register all Epoll interests now that all target OFDs are live.
        for (ep_idx, ep_snap) in self.epolls.iter().enumerate() {
            let ep_id = guard.restored_epoll_ids[ep_idx];
            for entry in &ep_snap.interests {
                let target_fh = guard.restored_ofds[entry.target_ofd_id as usize];
                vfs.epoll_registry().restore_interest(
                    vfs,
                    thread,
                    ep_id,
                    entry.target_fd,
                    target_fh,
                    EpollEvent {
                        events: entry.events,
                        data: entry.user_data,
                    },
                    entry.disabled,
                )?;
            }
        }

        // 8. Rebuild FdTables, taking +1 external pin per installed FD slot.
        for tbl_snap in &self.fd_tables {
            let fd_table = FdTable::new(tbl_snap.nofile_limit);
            // Insert before populating so rollback closes any partially-installed FDs on error.
            guard
                .fd_tables
                .insert(tbl_snap.table_id, Arc::clone(&fd_table));
            for entry in &tbl_snap.entries {
                let fh = guard.restored_ofds[entry.ofd_id as usize];
                {
                    let pin = thread.pin();
                    if !vfs.file_table().try_pin_external(&pin, fh) {
                        return Err(VfsSnapshotError::Errno(Errno::EBADF));
                    }
                }
                let cloexec = (entry.fd_flags & FD_CLOEXEC) != 0;
                if let Err(e) = fd_table.install_at(entry.fd, fh, cloexec) {
                    vfs.file_table().unpin_and_release(
                        thread,
                        vfs.mounts(),
                        vfs.ops_registry(),
                        fh,
                    );
                    return Err(e.into());
                }
            }
        }

        // 9. Drop the temporary +1 builder pin on every restored OFD so pin counts equal exact FD refs.
        for fh in guard.restored_ofds.drain(..) {
            vfs.file_table()
                .unpin_and_release(thread, vfs.mounts(), vfs.ops_registry(), fh);
        }

        // 10. Restore FsContexts.
        if !self.fs_contexts.is_empty() {
            let rctx = guard
                .temp_root_ctx
                .ok_or(VfsSnapshotError::Errno(Errno::ENOENT))?;
            for ctx_snap in &self.fs_contexts {
                let root_p = vfs.lookup_path(
                    thread,
                    rctx,
                    ctx_snap.root_path.as_bytes(),
                    LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
                )?;
                let cwd_p = match vfs.lookup_path(
                    thread,
                    rctx,
                    ctx_snap.cwd_path.as_bytes(),
                    LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        vfs.unpin_path(thread, root_p);
                        return Err(e.into());
                    }
                };
                let ctx_h = vfs.fs_contexts().create(
                    thread,
                    vfs.mounts(),
                    root_p,
                    cwd_p,
                    ctx_snap.umask,
                )?;
                if ctx_snap.ctty_pty_id != 0 {
                    let _ = vfs
                        .fs_contexts()
                        .set_controlling_tty(ctx_h, Some(ctx_snap.ctty_pty_id));
                }
                guard.fs_contexts.insert(ctx_snap.context_id, ctx_h);
            }
        }

        Ok(())
    }
}

fn ensure_mountpoint_dir(
    vfs: &Vfs,
    thread: &RegisteredThread,
    root_ctx: Handle<FsContext>,
    mountpoint: &str,
) -> Result<(), VfsSnapshotError> {
    if let Ok(p) = vfs.lookup_path(
        thread,
        root_ctx,
        mountpoint.as_bytes(),
        LookupFlags::FOLLOW_LAST_SYMLINK | LookupFlags::MUST_BE_DIR,
    ) {
        vfs.unpin_path(thread, p);
        return Ok(());
    }
    let mut cur = String::new();
    for comp in mountpoint.split('/').filter(|s| !s.is_empty()) {
        cur.push('/');
        cur.push_str(comp);
        match vfs.mkdir(thread, root_ctx, cur.as_bytes(), 0o755) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[allow(clippy::type_complexity)]
fn restore_mount_fs(
    vfs: &Vfs,
    thread: &RegisteredThread,
    mount_snap: &MountSnapshot,
) -> Result<
    (
        Arc<Filesystem>,
        HashMap<u64, (Handle<Dentry>, Handle<Inode>)>,
        Vec<PendingUnlink>,
        Vec<u64>,
    ),
    VfsSnapshotError,
> {
    let by_ino: HashMap<u64, &InodeSnapshot> =
        mount_snap.inodes.iter().map(|i| (i.ino, i)).collect();
    let root_snap = by_ino.get(&mount_snap.root_ino).ok_or_else(|| {
        VfsSnapshotError::Corrupt(format!("missing root inode {}", mount_snap.root_ino))
    })?;

    let mut buf_guard = BufferRollbackGuard::new(vfs, thread);

    let fs = match mount_snap.fs_kind {
        MountFsKind::TmpFs => {
            let cfg = TmpFsConfig {
                max_bytes: mount_snap.max_bytes,
                max_inodes: mount_snap.max_inodes,
                root_mode: root_snap.mode & S_ALLPERMS,
            };
            TmpFs::new(
                Arc::clone(vfs.quiescence()),
                thread,
                cfg,
                Arc::clone(vfs.mem_store()),
            )?
            .filesystem()
        }
        MountFsKind::MemFs => MemFs::new(
            Arc::clone(vfs.quiescence()),
            thread,
            Arc::clone(vfs.mem_store()),
        )?
        .filesystem(),
    };

    let mut ino_map: HashMap<u64, (Handle<Dentry>, Handle<Inode>)> =
        HashMap::with_capacity(mount_snap.inodes.len());
    ino_map.insert(mount_snap.root_ino, (fs.root_dentry(), fs.root_inode()));

    // Collect root child names so temporary names for unlinked inodes never collide.
    let mut root_names: HashSet<Vec<u8>> = HashSet::new();
    if let InodePayload::Directory { children } = &root_snap.payload {
        for c in children {
            root_names.insert(c.name.clone());
        }
    }

    // BFS over directory tree: create first link via create_entry, additional links via link_inode.
    let mut queue: VecDeque<u64> = VecDeque::new();
    queue.push_back(mount_snap.root_ino);

    while let Some(dir_ino) = queue.pop_front() {
        let dir_snap = by_ino[&dir_ino];
        let parent_dentry = ino_map[&dir_ino].0;
        let InodePayload::Directory { children } = &dir_snap.payload else {
            continue;
        };

        for child in children {
            if let Some(&(_, existing_inode)) = ino_map.get(&child.ino) {
                let _ = fs.link_inode(thread, parent_dentry, &child.name, existing_inode, false)?;
                continue;
            }
            let child_snap = by_ino[&child.ino];
            let (child_d, child_i) = create_restored_inode(
                vfs,
                thread,
                &fs,
                parent_dentry,
                &child.name,
                child_snap,
                &mut buf_guard.backend_ids,
            )?;
            ino_map.insert(child.ino, (child_d, child_i));
            if matches!(child_snap.payload, InodePayload::Directory { .. }) {
                queue.push_back(child.ino);
            }
        }
    }

    // Restore unlinked-but-open inodes at unique temporary root entries; removed after OFDs pin them.
    let mut pending_unlinks: Vec<PendingUnlink> = Vec::new();
    let mut orphan_seq: u64 = 0;
    for inode_snap in &mount_snap.inodes {
        if ino_map.contains_key(&inode_snap.ino) {
            continue;
        }
        let temp_name = loop {
            let cand = format!(".__rvfs_unlinked_{orphan_seq}").into_bytes();
            orphan_seq += 1;
            if root_names.insert(cand.clone()) {
                break cand;
            }
        };
        let (d, i) = create_restored_inode(
            vfs,
            thread,
            &fs,
            fs.root_dentry(),
            &temp_name,
            inode_snap,
            &mut buf_guard.backend_ids,
        )?;
        ino_map.insert(inode_snap.ino, (d, i));
        pending_unlinks.push(PendingUnlink {
            fs: Arc::clone(&fs),
            name: temp_name,
            is_dir: matches!(inode_snap.payload, InodePayload::Directory { .. }),
        });
    }

    // Restore exact mode/uid/gid/timestamps on every inode AFTER all child mutations.
    let mut max_ino = mount_snap.root_ino;
    for inode_snap in &mount_snap.inodes {
        max_ino = max_ino.max(inode_snap.ino);
        if let Some(&(_, inode_h)) = ino_map.get(&inode_snap.ino) {
            fs.update_inode_meta(inode_h, |m| {
                m.mode = (m.mode & S_IFMT) | (inode_snap.mode & S_ALLPERMS);
                m.uid = inode_snap.uid;
                m.gid = inode_snap.gid;
                m.atime_ns = inode_snap.atime_ns;
                m.mtime_ns = inode_snap.mtime_ns;
                m.ctime_ns = inode_snap.ctime_ns;
            })?;
        }
    }
    fs.advance_next_ino_past(max_ino);

    let backend_ids = buf_guard.disarm_into_ids();
    Ok((fs, ino_map, pending_unlinks, backend_ids))
}

fn create_restored_inode(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs: &Filesystem,
    parent: Handle<Dentry>,
    name: &[u8],
    snap: &InodeSnapshot,
    allocated_buffers: &mut Vec<u64>,
) -> Result<(Handle<Dentry>, Handle<Inode>), VfsSnapshotError> {
    let perms = snap.mode & S_ALLPERMS;
    match &snap.payload {
        InodePayload::Directory { .. } => {
            let mut spec = CreateInodeSpec::directory(perms);
            spec.explicit_ino = Some(snap.ino);
            Ok(fs.create_entry(thread, parent, name, &spec, false)?)
        }
        InodePayload::Regular { data, paged } => {
            let len_i64 = i64::try_from(data.len()).map_err(|_| Errno::EFBIG)?;
            fs.adjust_bytes(len_i64)?;
            let backend_id = vfs.mem_store().alloc_buffer();
            let mut spec = CreateInodeSpec::regular(perms, backend_id);
            spec.size = data.len() as u64;
            spec.explicit_ino = Some(snap.ino);
            let res = vfs
                .mem_store()
                .write_initial(backend_id, data)
                .and_then(|()| fs.create_entry(thread, parent, name, &spec, false));
            let (d, i) = match res {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = vfs.mem_store().remove_buffer(thread, backend_id);
                    let _ = fs.adjust_bytes(-len_i64);
                    return Err(e.into());
                }
            };
            allocated_buffers.push(backend_id);
            if *paged && vfs.mem_store().has_content_host() {
                let _ = vfs.mem_store().file_content(thread, backend_id, fs, i)?;
            }
            Ok((d, i))
        }
        InodePayload::Symlink { target } => {
            let mut spec = CreateInodeSpec::symlink(target.clone());
            spec.explicit_ino = Some(snap.ino);
            Ok(fs.create_entry(thread, parent, name, &spec, false)?)
        }
        InodePayload::Fifo | InodePayload::Special => {
            let mut spec = CreateInodeSpec::special(snap.mode, snap.rdev);
            spec.explicit_ino = Some(snap.ino);
            Ok(fs.create_entry(thread, parent, name, &spec, false)?)
        }
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

impl VfsSnapshot {
    fn validate(&self) -> Result<(), VfsSnapshotError> {
        if self.mounts.len() > MAX_MOUNTS {
            return Err(VfsSnapshotError::Corrupt("too many mounts".to_owned()));
        }
        let mut seen_mountpoints = HashSet::new();
        let mut mount_ino_maps: Vec<HashMap<u64, &InodeSnapshot>> =
            Vec::with_capacity(self.mounts.len());

        for (m_idx, m) in self.mounts.iter().enumerate() {
            if m.mountpoint.is_empty()
                || !m.mountpoint.starts_with('/')
                || m.mountpoint.len() > MAX_PATH_LEN
                || m.mountpoint.as_bytes().contains(&0)
            {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "invalid mountpoint {:?}",
                    m.mountpoint
                )));
            }
            if !seen_mountpoints.insert(m.mountpoint.as_str()) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate mountpoint {:?}",
                    m.mountpoint
                )));
            }
            if m.inodes.len() > MAX_INODES_PER_MOUNT {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "mount {m_idx} exceeds inode limit"
                )));
            }
            let mut ino_map: HashMap<u64, &InodeSnapshot> =
                HashMap::with_capacity(m.inodes.len().min(1024));
            let mut root_is_dir = false;
            for inode in &m.inodes {
                if ino_map.insert(inode.ino, inode).is_some() {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "duplicate inode {} in mount {m_idx}",
                        inode.ino
                    )));
                }
                let ftype = file_type(inode.mode);
                let mode_matches = match &inode.payload {
                    InodePayload::Directory { .. } => ftype == S_IFDIR,
                    InodePayload::Regular { .. } => ftype == S_IFREG,
                    InodePayload::Symlink { .. } => ftype == S_IFLNK,
                    InodePayload::Fifo => ftype == S_IFIFO,
                    InodePayload::Special => matches!(ftype, S_IFCHR | S_IFBLK | S_IFSOCK),
                };
                if !mode_matches {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "inode {} in mount {m_idx} has mode type {ftype:#o} mismatched with payload",
                        inode.ino
                    )));
                }
                if inode.ino == m.root_ino
                    && matches!(inode.payload, InodePayload::Directory { .. })
                {
                    root_is_dir = true;
                }
                if let InodePayload::Regular { data, .. } = &inode.payload
                    && data.len() > MAX_FILE_PAYLOAD_LEN
                {
                    return Err(VfsSnapshotError::Corrupt(
                        "regular file payload exceeds maximum".to_owned(),
                    ));
                }
                if let InodePayload::Symlink { target } = &inode.payload
                    && (target.is_empty() || target.len() > MAX_PATH_LEN || target.contains(&0))
                {
                    return Err(VfsSnapshotError::Corrupt(
                        "invalid symlink target".to_owned(),
                    ));
                }
            }
            if !root_is_dir {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "mount {m_idx} root_ino {} missing or not a directory",
                    m.root_ino
                )));
            }

            // Validate directory entries, reject root-as-child and hard-linked directories.
            let mut dir_parents: HashMap<u64, u64> = HashMap::new();
            for inode in &m.inodes {
                if let InodePayload::Directory { children } = &inode.payload {
                    if children.len() > MAX_DIRENTS_PER_DIR {
                        return Err(VfsSnapshotError::Corrupt(
                            "directory exceeds max entries".to_owned(),
                        ));
                    }
                    let mut seen_names = HashSet::new();
                    for c in children {
                        if c.name.is_empty()
                            || c.name.len() > MAX_NAME_LEN
                            || c.name.contains(&b'/')
                            || c.name.contains(&0)
                            || c.name == b"."
                            || c.name == b".."
                        {
                            return Err(VfsSnapshotError::Corrupt(
                                "invalid directory entry name".to_owned(),
                            ));
                        }
                        if !seen_names.insert(c.name.as_slice()) {
                            return Err(VfsSnapshotError::Corrupt(
                                "duplicate directory entry name".to_owned(),
                            ));
                        }
                        let Some(target) = ino_map.get(&c.ino) else {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "dangling dirent target inode {} in mount {m_idx}",
                                c.ino
                            )));
                        };
                        if matches!(target.payload, InodePayload::Directory { .. }) {
                            if c.ino == m.root_ino {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "directory entry targets root_ino {} in mount {m_idx}",
                                    m.root_ino
                                )));
                            }
                            if dir_parents.insert(c.ino, inode.ino).is_some() {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "hard-linked directory inode {} in mount {m_idx}",
                                    c.ino
                                )));
                            }
                        }
                    }
                }
            }

            // Iterative 3-color DFS over all directory inodes to reject any directory cycle
            // (including self-loops and disconnected cycles unreachable from root_ino).
            let mut color: HashMap<u64, u8> = HashMap::new();
            let mut dfs_stack: Vec<(u64, usize)> = Vec::new();
            for inode in &m.inodes {
                if !matches!(inode.payload, InodePayload::Directory { .. })
                    || color.contains_key(&inode.ino)
                {
                    continue;
                }
                color.insert(inode.ino, 1);
                dfs_stack.push((inode.ino, 0));
                while let Some(&(cur_ino, _)) = dfs_stack.last() {
                    let InodePayload::Directory { children } = &ino_map[&cur_ino].payload else {
                        unreachable!();
                    };
                    let mut next_push: Option<u64> = None;
                    let idx_ref = &mut dfs_stack.last_mut().unwrap().1;
                    while *idx_ref < children.len() {
                        let child_ino = children[*idx_ref].ino;
                        *idx_ref += 1;
                        if !matches!(ino_map[&child_ino].payload, InodePayload::Directory { .. }) {
                            continue;
                        }
                        match color.get(&child_ino).copied() {
                            Some(1) => {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "directory cycle involving inode {child_ino} in mount {m_idx}"
                                )));
                            }
                            Some(2) => {}
                            _ => {
                                next_push = Some(child_ino);
                                break;
                            }
                        }
                    }
                    if let Some(child_ino) = next_push {
                        color.insert(child_ino, 1);
                        dfs_stack.push((child_ino, 0));
                    } else {
                        color.insert(cur_ino, 2);
                        dfs_stack.pop();
                    }
                }
            }

            // Verify every directory unreachable from root_ino (an unlinked-but-open directory)
            // has no children and no parent directory entry.
            let mut reachable_dirs: HashSet<u64> = HashSet::new();
            let mut bfs: VecDeque<u64> = VecDeque::new();
            reachable_dirs.insert(m.root_ino);
            bfs.push_back(m.root_ino);
            while let Some(dir_ino) = bfs.pop_front() {
                if let InodePayload::Directory { children } = &ino_map[&dir_ino].payload {
                    for c in children {
                        if matches!(ino_map[&c.ino].payload, InodePayload::Directory { .. })
                            && reachable_dirs.insert(c.ino)
                        {
                            bfs.push_back(c.ino);
                        }
                    }
                }
            }
            for inode in &m.inodes {
                if let InodePayload::Directory { children } = &inode.payload
                    && !reachable_dirs.contains(&inode.ino)
                {
                    if !children.is_empty() {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "unlinked directory inode {} in mount {m_idx} is not empty",
                            inode.ino
                        )));
                    }
                    if dir_parents.contains_key(&inode.ino) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "unreachable directory inode {} in mount {m_idx} has a parent entry",
                            inode.ino
                        )));
                    }
                }
            }

            mount_ino_maps.push(ino_map);
        }

        if self.fs_contexts.len() > MAX_FS_CONTEXTS {
            return Err(VfsSnapshotError::Corrupt("too many FsContexts".to_owned()));
        }
        let mut seen_ctxs = HashSet::new();
        for c in &self.fs_contexts {
            if !seen_ctxs.insert(c.context_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FsContext id {}",
                    c.context_id
                )));
            }
            if c.cwd_path.is_empty()
                || c.cwd_path.len() > MAX_PATH_LEN
                || c.root_path.is_empty()
                || c.root_path.len() > MAX_PATH_LEN
            {
                return Err(VfsSnapshotError::Corrupt(
                    "invalid FsContext path".to_owned(),
                ));
            }
            if c.ctty_pty_id == u64::MAX {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "FsContext {} ctty_pty_id must be < u64::MAX",
                    c.context_id
                )));
            }
        }

        if self.pipes.len() > MAX_PIPES {
            return Err(VfsSnapshotError::Corrupt("too many pipes".to_owned()));
        }
        let mut seen_fifo_targets: HashSet<(u32, u64)> = HashSet::new();
        for (i, p) in self.pipes.iter().enumerate() {
            let cap = p.capacity as usize;
            if !(MIN_PIPE_CAPACITY..=MAX_PIPE_CAPACITY).contains(&cap) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pipe {i} capacity {cap} out of bounds"
                )));
            }
            if p.data.len() > cap || p.data.len() > MAX_PIPE_DATA_LEN {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pipe {i} data len {} exceeds capacity {cap}",
                    p.data.len()
                )));
            }
            if let Some((m_idx, ino)) = p.fifo_target {
                let map = mount_ino_maps.get(m_idx as usize).ok_or_else(|| {
                    VfsSnapshotError::Corrupt(format!("pipe {i} invalid fifo mount_idx {m_idx}"))
                })?;
                let target_inode = map.get(&ino).ok_or_else(|| {
                    VfsSnapshotError::Corrupt(format!("pipe {i} invalid fifo ino {ino}"))
                })?;
                if !matches!(target_inode.payload, InodePayload::Fifo) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "pipe {i} fifo_target ({m_idx}, {ino}) is not a FIFO inode"
                    )));
                }
                if !seen_fifo_targets.insert((m_idx, ino)) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "duplicate pipe fifo_target ({m_idx}, {ino})"
                    )));
                }
            }
        }

        if self.eventfds.len() > MAX_EVENTFDS {
            return Err(VfsSnapshotError::Corrupt("too many eventfds".to_owned()));
        }
        for (i, e) in self.eventfds.iter().enumerate() {
            if e.counter > EVENTFD_MAX_COUNTER {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "eventfd {i} counter overflows EVENTFD_MAX_COUNTER"
                )));
            }
        }

        if self.ptys.len() > MAX_PTYS {
            return Err(VfsSnapshotError::Corrupt("too many ptys".to_owned()));
        }
        if self.pty_next_id == 0 {
            return Err(VfsSnapshotError::Corrupt("pty_next_id is 0".to_owned()));
        }
        let mut seen_pty_ids = HashSet::with_capacity(self.ptys.len());
        let mut seen_pty_indices = HashSet::with_capacity(self.ptys.len());
        for (i, p) in self.ptys.iter().enumerate() {
            if p.id == 0 || p.id == u64::MAX || !seen_pty_ids.insert(p.id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} invalid or duplicate id {}",
                    p.id
                )));
            }
            if !seen_pty_indices.insert(p.index) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} duplicate index {}",
                    p.index
                )));
            }
            if p.fg_pgrp < 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} negative fg_pgrp {}",
                    p.fg_pgrp
                )));
            }
            if (p.pkt_status & !(TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE)) != 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} invalid pkt_status {:#x}",
                    p.pkt_status
                )));
            }
            if p.canon_line.len() > PTY_CANON_LINE_MAX {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} canon_line exceeds maximum"
                )));
            }
            if p.master_read_buf.len() > PTY_BUF_CAPACITY {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} master_read_buf exceeds capacity"
                )));
            }
            if p.slave_ready.len() > PTY_BUF_CAPACITY {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} slave_ready record count exceeds bound"
                )));
            }
            let mut ready_bytes = 0usize;
            for rec in &p.slave_ready {
                let len = match rec {
                    PtySlaveRecordSnapshot::Line(v) | PtySlaveRecordSnapshot::Raw(v) => {
                        if v.is_empty() {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "pty {i} empty slave_ready data record"
                            )));
                        }
                        v.len()
                    }
                    PtySlaveRecordSnapshot::Eof => 0,
                };
                ready_bytes = ready_bytes.saturating_add(len);
                if ready_bytes > PTY_BUF_CAPACITY {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "pty {i} slave_ready bytes exceed capacity"
                    )));
                }
            }
            if p.pending_signals.len() > MAX_PENDING_SIGNAL_EVENTS {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} pending_signals exceeds bound"
                )));
            }
        }

        if self.open_files.len() > MAX_OPEN_FILES {
            return Err(VfsSnapshotError::Corrupt("too many open files".to_owned()));
        }
        let mut pty_master_counts = vec![0u32; self.ptys.len()];
        let mut pty_slave_counts = vec![0u32; self.ptys.len()];
        // An eventfd or an epoll instance is destroyed by the release of its one description.
        let mut eventfd_claimed = vec![false; self.eventfds.len()];
        let mut epoll_claimed = vec![false; self.epolls.len()];
        for (i, ofd) in self.open_files.iter().enumerate() {
            match &ofd.target {
                OpenFileTarget::MountInode {
                    mount_idx,
                    ino,
                    file_kind,
                } => {
                    let map = mount_ino_maps.get(*mount_idx as usize).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!("ofd {i} invalid mount_idx {mount_idx}"))
                    })?;
                    let target_inode = map.get(ino).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!("ofd {i} invalid inode {ino}"))
                    })?;
                    let kind = FileKind::from_raw(*file_kind);
                    let kind_matches = matches!(
                        (&target_inode.payload, kind),
                        (InodePayload::Regular { .. }, FileKind::REGULAR)
                            | (InodePayload::Directory { .. }, FileKind::DIRECTORY)
                            | (InodePayload::Symlink { .. }, FileKind::SYMLINK)
                    );
                    if !kind_matches {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} file_kind {} does not match target inode {ino} payload",
                            kind.raw()
                        )));
                    }
                }
                OpenFileTarget::ImagePath { path, file_kind } => {
                    if path.len() > MAX_PATH_LEN
                        || path.first() != Some(&b'/')
                        || path.contains(&0)
                        || (path.len() > 1
                            && path[1..]
                                .split(|&b| b == b'/')
                                .any(|c| c.is_empty() || c == b"." || c == b".."))
                        || !matches!(
                            FileKind::from_raw(*file_kind),
                            FileKind::EXTENT_FILE | FileKind::DIRECTORY | FileKind::SYMLINK
                        )
                    {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid image path or kind"
                        )));
                    }
                }
                OpenFileTarget::CharDev { path, char_dev_tag } => {
                    if path.len() > MAX_PATH_LEN
                        || path.as_bytes().contains(&0)
                        || (!path.is_empty() && !path.starts_with('/'))
                        || !is_supported_char_dev(*char_dev_tag)
                    {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid char dev"
                        )));
                    }
                }
                OpenFileTarget::Pipe {
                    pipe_idx,
                    backend_aux,
                    fifo_mount_inode,
                } => {
                    if (*pipe_idx as usize) >= self.pipes.len() {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pipe_idx {pipe_idx}"
                        )));
                    }
                    if (*backend_aux & 3) > PIPE_END_BOTH {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pipe end tag {}",
                            *backend_aux & 3
                        )));
                    }
                    if let Some((m_idx, ino)) = fifo_mount_inode {
                        let map = mount_ino_maps.get(*m_idx as usize).ok_or_else(|| {
                            VfsSnapshotError::Corrupt(format!(
                                "ofd {i} invalid fifo mount_idx {m_idx}"
                            ))
                        })?;
                        let target_inode = map.get(ino).ok_or_else(|| {
                            VfsSnapshotError::Corrupt(format!("ofd {i} invalid fifo inode {ino}"))
                        })?;
                        if !matches!(target_inode.payload, InodePayload::Fifo) {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "ofd {i} fifo_mount_inode ({m_idx}, {ino}) is not a FIFO inode"
                            )));
                        }
                    }
                }
                OpenFileTarget::EventFd { eventfd_idx } => {
                    let Some(claimed) = eventfd_claimed.get_mut(*eventfd_idx as usize) else {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid eventfd_idx {eventfd_idx}"
                        )));
                    };
                    if core::mem::replace(claimed, true) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "duplicate eventfd OFD for eventfd_idx {eventfd_idx}"
                        )));
                    }
                }
                OpenFileTarget::Epoll { epoll_idx } => {
                    let Some(claimed) = epoll_claimed.get_mut(*epoll_idx as usize) else {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid epoll_idx {epoll_idx}"
                        )));
                    };
                    if core::mem::replace(claimed, true) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "duplicate epoll OFD for epoll_idx {epoll_idx}"
                        )));
                    }
                }
                OpenFileTarget::PtyMaster { pty_idx } => {
                    if OpenFlags::from_bits(ofd.status_flags).contains(OpenFlags::PATH) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} PTY master must not have O_PATH"
                        )));
                    }
                    let Some(p) = self.ptys.get(*pty_idx as usize) else {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pty_idx {pty_idx}"
                        )));
                    };
                    if !p.master_open {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} references closed PTY master {pty_idx}"
                        )));
                    }
                    let count = &mut pty_master_counts[*pty_idx as usize];
                    *count = count.saturating_add(1);
                    if *count > 1 {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "duplicate PTY master OFD for pty_idx {pty_idx}"
                        )));
                    }
                }
                OpenFileTarget::PtySlave { pty_idx, .. } => {
                    if OpenFlags::from_bits(ofd.status_flags).contains(OpenFlags::PATH) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} PTY slave must not have O_PATH"
                        )));
                    }
                    if (*pty_idx as usize) >= self.ptys.len() {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pty_idx {pty_idx}"
                        )));
                    }
                    pty_slave_counts[*pty_idx as usize] =
                        pty_slave_counts[*pty_idx as usize].saturating_add(1);
                }
                OpenFileTarget::Opaque { file_kind, data } => {
                    let kind = FileKind::from_raw(*file_kind);
                    if (*file_kind as usize) >= MAX_FILE_KINDS
                        || matches!(
                            kind,
                            FileKind::UNKNOWN
                                | FileKind::REGULAR
                                | FileKind::DIRECTORY
                                | FileKind::SYMLINK
                                | FileKind::CHAR_DEV
                                | FileKind::PIPE
                                | FileKind::EVENTFD
                                | FileKind::EPOLL
                                | FileKind::PTY_MASTER
                                | FileKind::PTY_SLAVE
                                | FileKind::EXTENT_FILE
                        )
                    {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid opaque file_kind {file_kind}"
                        )));
                    }
                    if OpenFlags::from_bits(ofd.status_flags).contains(OpenFlags::PATH) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} opaque file must not have O_PATH"
                        )));
                    }
                    if data.is_empty() || data.len() > MAX_OPAQUE_FILE_DATA_LEN {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid opaque file payload length {}",
                            data.len()
                        )));
                    }
                }
            }
        }
        for (i, p) in self.ptys.iter().enumerate() {
            if !p.master_open && pty_slave_counts[i] == 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} has closed master and zero open slave descriptors"
                )));
            }
        }

        if self.epolls.len() > MAX_EPOLLS {
            return Err(VfsSnapshotError::Corrupt(
                "too many epoll instances".to_owned(),
            ));
        }
        for (i, ep) in self.epolls.iter().enumerate() {
            if ep.interests.len() > MAX_EPOLL_INTERESTS {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "epoll {i} exceeds interest limit"
                )));
            }
            let mut seen_keys = HashSet::new();
            for it in &ep.interests {
                if (it.target_ofd_id as usize) >= self.open_files.len() {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "epoll {i} interest target_ofd_id {} out of range",
                        it.target_ofd_id
                    )));
                }
                if !seen_keys.insert((it.target_fd, it.target_ofd_id)) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "epoll {i} duplicate interest ({}, {})",
                        it.target_fd, it.target_ofd_id
                    )));
                }
            }
        }

        if self.fd_tables.len() > MAX_FD_TABLES {
            return Err(VfsSnapshotError::Corrupt("too many FdTables".to_owned()));
        }
        let mut seen_tbls = HashSet::new();
        for t in &self.fd_tables {
            if !seen_tbls.insert(t.table_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FdTable id {}",
                    t.table_id
                )));
            }
            if t.nofile_limit == 0 || t.nofile_limit > MAX_FD_LIMIT {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "FdTable {} invalid nofile_limit {}",
                    t.table_id, t.nofile_limit
                )));
            }
            if t.entries.len() > MAX_FDS_PER_TABLE {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "FdTable {} exceeds max FDs",
                    t.table_id
                )));
            }
            let mut seen_fds = HashSet::new();
            for e in &t.entries {
                if e.fd >= t.nofile_limit {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "FdTable {} fd {} >= nofile_limit {}",
                        t.table_id, e.fd, t.nofile_limit
                    )));
                }
                if !seen_fds.insert(e.fd) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "FdTable {} duplicate fd {}",
                        t.table_id, e.fd
                    )));
                }
                if (e.ofd_id as usize) >= self.open_files.len() {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "FdTable {} fd {} invalid ofd_id {}",
                        t.table_id, e.fd, e.ofd_id
                    )));
                }
            }
        }

        if self.mount_devs.len() > MAX_MOUNTS {
            return Err(VfsSnapshotError::Corrupt(
                "too many mount_devs entries".to_owned(),
            ));
        }
        let mut seen_mount_dev_paths = HashSet::with_capacity(self.mount_devs.len());
        let mut seen_mount_dev_ids = HashSet::with_capacity(self.mount_devs.len());
        for (path, dev) in &self.mount_devs {
            if path.is_empty() || !path.starts_with('/') || path.len() > MAX_PATH_LEN {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "invalid mount_devs mountpoint {path:?}"
                )));
            }
            if *dev == 0 || *dev == u64::MAX {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "invalid mount_devs FsId {dev} for {path:?}"
                )));
            }
            if !seen_mount_dev_paths.insert(path.as_str()) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate mount_devs mountpoint {path:?}"
                )));
            }
            if !seen_mount_dev_ids.insert(*dev) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate mount_devs FsId {dev}"
                )));
            }
        }

        Ok(())
    }

    /// Cross-check externally owned PTY master ids (the restore-side mirror of
    /// `external_master_ptys` on capture) against this snapshot's PTYs and guest
    /// `PtyMaster` open file descriptions.
    pub fn validate_external_master_ptys(
        &self,
        external_master_ptys: &[u64],
    ) -> Result<(), VfsSnapshotError> {
        let mut has_guest_master = vec![false; self.ptys.len()];
        for (i, ofd) in self.open_files.iter().enumerate() {
            if let OpenFileTarget::PtyMaster { pty_idx } = ofd.target {
                let Some(slot) = has_guest_master.get_mut(pty_idx as usize) else {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "ofd {i} invalid pty_idx {pty_idx}"
                    )));
                };
                *slot = true;
            }
        }
        let mut has_external_master = vec![false; self.ptys.len()];
        for &ext_id in external_master_ptys {
            let Some(pty_idx) = self.ptys.iter().position(|p| p.id == ext_id) else {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "external PTY master {ext_id} missing from VFS snapshot"
                )));
            };
            if !self.ptys[pty_idx].master_open {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "external PTY master {ext_id} references closed PTY master"
                )));
            }
            if has_guest_master[pty_idx] {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "external PTY master {ext_id} conflicts with guest PTY master description"
                )));
            }
            if has_external_master[pty_idx] {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate external PTY master {ext_id}"
                )));
            }
            has_external_master[pty_idx] = true;
        }
        for (i, p) in self.ptys.iter().enumerate() {
            if p.master_open && !has_guest_master[i] && !has_external_master[i] {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {} has open master without guest or external owner",
                    p.id
                )));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Binary Wire Format Codec (`RVFS0001`, version 4)
// ---------------------------------------------------------------------------

struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
        }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.u8(0),
            Some(x) => {
                self.u8(1);
                self.u64(x);
            }
        }
    }

    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], VfsSnapshotError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| VfsSnapshotError::Corrupt("offset overflow".to_owned()))?;
        if end > self.buf.len() {
            return Err(VfsSnapshotError::Corrupt(
                "unexpected end of buffer".to_owned(),
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, VfsSnapshotError> {
        Ok(self.read_exact(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, VfsSnapshotError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(VfsSnapshotError::Corrupt(format!("invalid bool byte {b}"))),
        }
    }

    fn u16(&mut self) -> Result<u16, VfsSnapshotError> {
        Ok(u16::from_le_bytes(self.read_exact(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, VfsSnapshotError> {
        Ok(u32::from_le_bytes(self.read_exact(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, VfsSnapshotError> {
        Ok(u64::from_le_bytes(self.read_exact(8)?.try_into().unwrap()))
    }

    fn opt_u64(&mut self) -> Result<Option<u64>, VfsSnapshotError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u64()?)),
            b => Err(VfsSnapshotError::Corrupt(format!("invalid option tag {b}"))),
        }
    }

    fn count(&mut self, max: usize, label: &str) -> Result<usize, VfsSnapshotError> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(VfsSnapshotError::Corrupt(format!(
                "{label} count {n} exceeds limit {max}"
            )));
        }
        Ok(n)
    }

    fn bytes(&mut self, max_len: usize, label: &str) -> Result<Vec<u8>, VfsSnapshotError> {
        let n = self.count(max_len, label)?;
        Ok(self.read_exact(n)?.to_vec())
    }

    fn string(&mut self, max_len: usize, label: &str) -> Result<String, VfsSnapshotError> {
        let raw = self.bytes(max_len, label)?;
        String::from_utf8(raw)
            .map_err(|_| VfsSnapshotError::Corrupt(format!("{label} is not valid UTF-8")))
    }
}

impl VfsSnapshot {
    /// Encode this snapshot into the deterministic `RVFS0001` binary wire format.
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.buf.extend_from_slice(&VFS_SNAPSHOT_MAGIC);
        e.u32(VFS_SNAPSHOT_VERSION);

        // 1. Mounts
        e.u32(self.mounts.len() as u32);
        for m in &self.mounts {
            e.str(&m.mountpoint);
            e.u8(match m.fs_kind {
                MountFsKind::TmpFs => 1,
                MountFsKind::MemFs => 2,
            });
            e.u32(m.mount_flags);
            e.opt_u64(m.max_bytes);
            e.opt_u64(m.max_inodes);
            e.u64(m.root_ino);
            e.u32(m.inodes.len() as u32);
            for ino in &m.inodes {
                e.u64(ino.ino);
                e.u32(ino.mode);
                e.u32(ino.uid);
                e.u32(ino.gid);
                e.u64(ino.rdev);
                e.u64(ino.atime_ns);
                e.u64(ino.mtime_ns);
                e.u64(ino.ctime_ns);
                match &ino.payload {
                    InodePayload::Directory { children } => {
                        e.u8(1);
                        e.u32(children.len() as u32);
                        for c in children {
                            e.bytes(&c.name);
                            e.u64(c.ino);
                        }
                    }
                    InodePayload::Regular { data, paged } => {
                        e.u8(2);
                        e.bool(*paged);
                        e.bytes(data);
                    }
                    InodePayload::Symlink { target } => {
                        e.u8(3);
                        e.bytes(target);
                    }
                    InodePayload::Fifo => e.u8(4),
                    InodePayload::Special => e.u8(5),
                }
            }
        }

        // 2. FsContexts
        e.u32(self.fs_contexts.len() as u32);
        for c in &self.fs_contexts {
            e.u32(c.context_id);
            e.str(&c.cwd_path);
            e.str(&c.root_path);
            e.u32(c.umask);
            e.u64(c.ctty_pty_id);
        }

        // 3. Pipes
        e.u32(self.pipes.len() as u32);
        for p in &self.pipes {
            e.u32(p.capacity);
            e.bytes(&p.data);
            match p.fifo_target {
                None => e.u8(0),
                Some((m_idx, ino)) => {
                    e.u8(1);
                    e.u32(m_idx);
                    e.u64(ino);
                }
            }
            e.u64(p.r_counter);
            e.u64(p.w_counter);
        }

        // 4. EventFds
        e.u32(self.eventfds.len() as u32);
        for ef in &self.eventfds {
            e.u64(ef.counter);
            e.bool(ef.semaphore);
        }

        // 5. Epolls
        e.u32(self.epolls.len() as u32);
        for ep in &self.epolls {
            e.u32(ep.interests.len() as u32);
            for it in &ep.interests {
                e.u32(it.target_fd);
                e.u32(it.target_ofd_id);
                e.u32(it.events);
                e.u64(it.user_data);
                e.bool(it.disabled);
            }
        }

        // 5b. PTYs
        e.u64(self.pty_next_id);
        e.u32(self.ptys.len() as u32);
        for p in &self.ptys {
            e.u64(p.id);
            e.u32(p.index);
            e.bool(p.locked);
            e.bool(p.master_open);
            e.bool(p.hung_up);
            e.bool(p.pts_unpublished);
            e.bool(p.slave_ever_opened);
            e.bool(p.packet_mode);
            e.u8(p.pkt_status);
            e.u32(p.session);
            e.u32(p.fg_pgrp as u32);
            e.u32(p.pts_mode);
            e.u32(p.pts_uid);
            e.u32(p.pts_gid);
            e.buf.extend_from_slice(&p.termios);
            e.buf.extend_from_slice(&p.winsize);
            e.u64(p.out_col);
            e.bytes(&p.canon_line);
            e.u32(p.slave_ready.len() as u32);
            for rec in &p.slave_ready {
                match rec {
                    PtySlaveRecordSnapshot::Line(v) => {
                        e.u8(1);
                        e.bytes(v);
                    }
                    PtySlaveRecordSnapshot::Raw(v) => {
                        e.u8(2);
                        e.bytes(v);
                    }
                    PtySlaveRecordSnapshot::Eof => {
                        e.u8(3);
                    }
                }
            }
            e.bytes(&p.master_read_buf);
            e.u32(p.pending_signals.len() as u32);
            for ev in &p.pending_signals {
                e.u32(ev.pty_index);
                e.u32(ev.pgrp as u32);
                e.u32(ev.signo as u32);
            }
        }

        // 6. OpenFileDescriptions
        e.u32(self.open_files.len() as u32);
        for ofd in &self.open_files {
            e.u32(ofd.status_flags);
            e.u64(ofd.offset);
            match &ofd.target {
                OpenFileTarget::MountInode {
                    mount_idx,
                    ino,
                    file_kind,
                } => {
                    e.u8(1);
                    e.u32(*mount_idx);
                    e.u64(*ino);
                    e.u16(*file_kind);
                }
                OpenFileTarget::ImagePath { path, file_kind } => {
                    e.u8(6);
                    e.bytes(path);
                    e.u16(*file_kind);
                }
                OpenFileTarget::CharDev { path, char_dev_tag } => {
                    e.u8(2);
                    e.str(path);
                    e.u64(*char_dev_tag);
                }
                OpenFileTarget::Pipe {
                    pipe_idx,
                    backend_aux,
                    fifo_mount_inode,
                } => {
                    e.u8(3);
                    e.u32(*pipe_idx);
                    e.u64(*backend_aux);
                    match fifo_mount_inode {
                        None => e.u8(0),
                        Some((m_idx, ino)) => {
                            e.u8(1);
                            e.u32(*m_idx);
                            e.u64(*ino);
                        }
                    }
                }
                OpenFileTarget::EventFd { eventfd_idx } => {
                    e.u8(4);
                    e.u32(*eventfd_idx);
                }
                OpenFileTarget::Epoll { epoll_idx } => {
                    e.u8(5);
                    e.u32(*epoll_idx);
                }
                OpenFileTarget::PtyMaster { pty_idx } => {
                    e.u8(7);
                    e.u32(*pty_idx);
                }
                OpenFileTarget::PtySlave { pty_idx, origin } => {
                    e.u8(8);
                    e.u32(*pty_idx);
                    e.u8(*origin as u8);
                }
                OpenFileTarget::Opaque { file_kind, data } => {
                    e.u8(9);
                    e.u16(*file_kind);
                    e.bytes(data);
                }
            }
        }

        // 7. FdTables
        e.u32(self.fd_tables.len() as u32);
        for t in &self.fd_tables {
            e.u32(t.table_id);
            e.u32(t.nofile_limit);
            e.u32(t.entries.len() as u32);
            for ent in &t.entries {
                e.u32(ent.fd);
                e.u32(ent.ofd_id);
                e.u32(ent.fd_flags);
            }
        }

        // 8. Mount device numbers (`FsId`)
        e.u32(self.mount_devs.len() as u32);
        for (mountpoint, dev) in &self.mount_devs {
            e.str(mountpoint);
            e.u64(*dev);
        }

        e.buf
    }

    /// Decode and strictly validate a `RVFS0001` binary snapshot buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self, VfsSnapshotError> {
        let mut d = Decoder::new(bytes);
        let magic = d.read_exact(8)?;
        if magic != VFS_SNAPSHOT_MAGIC {
            return Err(VfsSnapshotError::Corrupt(
                "invalid RVFS0001 magic header".to_owned(),
            ));
        }
        let version = d.u32()?;
        if version != VFS_SNAPSHOT_VERSION {
            return Err(VfsSnapshotError::Corrupt(format!(
                "unsupported RVFS snapshot version {version}"
            )));
        }

        // 1. Mounts
        let mount_count = d.count(MAX_MOUNTS, "mounts")?;
        let mut mounts = Vec::with_capacity(mount_count.min(64));
        for _ in 0..mount_count {
            let mountpoint = d.string(MAX_PATH_LEN, "mountpoint")?;
            let fs_kind = match d.u8()? {
                1 => MountFsKind::TmpFs,
                2 => MountFsKind::MemFs,
                t => {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "invalid mount fs_kind tag {t}"
                    )));
                }
            };
            let mount_flags = d.u32()?;
            let max_bytes = d.opt_u64()?;
            let max_inodes = d.opt_u64()?;
            let root_ino = d.u64()?;
            let inode_count = d.count(MAX_INODES_PER_MOUNT, "inodes")?;
            let mut inodes = Vec::with_capacity(inode_count.min(1024));
            for _ in 0..inode_count {
                let ino = d.u64()?;
                let mode = d.u32()?;
                let uid = d.u32()?;
                let gid = d.u32()?;
                let rdev = d.u64()?;
                let atime_ns = d.u64()?;
                let mtime_ns = d.u64()?;
                let ctime_ns = d.u64()?;
                let payload = match d.u8()? {
                    1 => {
                        let child_count = d.count(MAX_DIRENTS_PER_DIR, "dirents")?;
                        let mut children = Vec::with_capacity(child_count.min(256));
                        for _ in 0..child_count {
                            let name = d.bytes(MAX_NAME_LEN, "dirent name")?;
                            let child_ino = d.u64()?;
                            children.push(DirChildSnapshot {
                                name,
                                ino: child_ino,
                            });
                        }
                        InodePayload::Directory { children }
                    }
                    2 => {
                        let paged = d.bool()?;
                        let data = d.bytes(MAX_FILE_PAYLOAD_LEN, "file payload")?;
                        InodePayload::Regular { data, paged }
                    }
                    3 => {
                        let target = d.bytes(MAX_PATH_LEN, "symlink target")?;
                        InodePayload::Symlink { target }
                    }
                    4 => InodePayload::Fifo,
                    5 => InodePayload::Special,
                    t => {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "invalid inode payload tag {t}"
                        )));
                    }
                };
                inodes.push(InodeSnapshot {
                    ino,
                    mode,
                    uid,
                    gid,
                    rdev,
                    atime_ns,
                    mtime_ns,
                    ctime_ns,
                    payload,
                });
            }
            mounts.push(MountSnapshot {
                mountpoint,
                fs_kind,
                mount_flags,
                max_bytes,
                max_inodes,
                root_ino,
                inodes,
            });
        }

        // 2. FsContexts
        let ctx_count = d.count(MAX_FS_CONTEXTS, "fs_contexts")?;
        let mut fs_contexts = Vec::with_capacity(ctx_count.min(64));
        for _ in 0..ctx_count {
            let context_id = d.u32()?;
            let cwd_path = d.string(MAX_PATH_LEN, "cwd_path")?;
            let root_path = d.string(MAX_PATH_LEN, "root_path")?;
            let umask = d.u32()?;
            let ctty_pty_id = d.u64()?;
            fs_contexts.push(FsContextSnapshot {
                context_id,
                cwd_path,
                root_path,
                umask,
                ctty_pty_id,
            });
        }

        // 3. Pipes
        let pipe_count = d.count(MAX_PIPES, "pipes")?;
        let mut pipes = Vec::with_capacity(pipe_count.min(64));
        for _ in 0..pipe_count {
            let capacity = d.u32()?;
            let data = d.bytes(MAX_PIPE_DATA_LEN, "pipe data")?;
            let fifo_target = match d.u8()? {
                0 => None,
                1 => Some((d.u32()?, d.u64()?)),
                t => {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "invalid fifo_target tag {t}"
                    )));
                }
            };
            let r_counter = d.u64()?;
            let w_counter = d.u64()?;
            pipes.push(PipeSnapshot {
                capacity,
                data,
                fifo_target,
                r_counter,
                w_counter,
            });
        }

        // 4. EventFds
        let efd_count = d.count(MAX_EVENTFDS, "eventfds")?;
        let mut eventfds = Vec::with_capacity(efd_count.min(64));
        for _ in 0..efd_count {
            let counter = d.u64()?;
            let semaphore = d.bool()?;
            eventfds.push(EventFdSnapshot { counter, semaphore });
        }

        // 5. Epolls
        let ep_count = d.count(MAX_EPOLLS, "epolls")?;
        let mut epolls = Vec::with_capacity(ep_count.min(64));
        for _ in 0..ep_count {
            let interest_count = d.count(MAX_EPOLL_INTERESTS, "epoll interests")?;
            let mut interests = Vec::with_capacity(interest_count.min(256));
            for _ in 0..interest_count {
                let target_fd = d.u32()?;
                let target_ofd_id = d.u32()?;
                let events = d.u32()?;
                let user_data = d.u64()?;
                let disabled = d.bool()?;
                interests.push(EpollInterestEntry {
                    target_fd,
                    target_ofd_id,
                    events,
                    user_data,
                    disabled,
                });
            }
            epolls.push(EpollSnapshot { interests });
        }

        // 5b. PTYs
        let pty_next_id = d.u64()?;
        let pty_count = d.count(MAX_PTYS, "ptys")?;
        let mut ptys = Vec::with_capacity(pty_count.min(64));
        for _ in 0..pty_count {
            let id = d.u64()?;
            let index = d.u32()?;
            let locked = d.bool()?;
            let master_open = d.bool()?;
            let hung_up = d.bool()?;
            let pts_unpublished = d.bool()?;
            let slave_ever_opened = d.bool()?;
            let packet_mode = d.bool()?;
            let pkt_status = d.u8()?;
            let session = d.u32()?;
            let fg_pgrp = d.u32()? as i32;
            let pts_mode = d.u32()?;
            let pts_uid = d.u32()?;
            let pts_gid = d.u32()?;
            let termios: [u8; 36] = d.read_exact(36)?.try_into().unwrap();
            let winsize: [u8; 8] = d.read_exact(8)?.try_into().unwrap();
            let out_col = d.u64()?;
            let canon_line = d.bytes(PTY_CANON_LINE_MAX, "pty canon_line")?;
            let rec_count = d.count(PTY_BUF_CAPACITY, "pty slave_ready")?;
            let mut slave_ready = Vec::with_capacity(rec_count.min(256));
            let mut ready_bytes = 0usize;
            for _ in 0..rec_count {
                let remaining = PTY_BUF_CAPACITY - ready_bytes;
                let rec = match d.u8()? {
                    1 => {
                        let v = d.bytes(remaining, "pty slave_ready line")?;
                        ready_bytes += v.len();
                        PtySlaveRecordSnapshot::Line(v)
                    }
                    2 => {
                        let v = d.bytes(remaining, "pty slave_ready raw")?;
                        ready_bytes += v.len();
                        PtySlaveRecordSnapshot::Raw(v)
                    }
                    3 => PtySlaveRecordSnapshot::Eof,
                    t => {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "invalid pty slave_ready tag {t}"
                        )));
                    }
                };
                slave_ready.push(rec);
            }
            let master_read_buf = d.bytes(PTY_BUF_CAPACITY, "pty master_read_buf")?;
            let sig_count = d.count(MAX_PENDING_SIGNAL_EVENTS, "pty pending_signals")?;
            let mut pending_signals = Vec::with_capacity(sig_count);
            for _ in 0..sig_count {
                let pty_index = d.u32()?;
                let pgrp = d.u32()? as i32;
                let signo = d.u32()? as i32;
                pending_signals.push(PtySignalEventSnapshot {
                    pty_index,
                    pgrp,
                    signo,
                });
            }
            ptys.push(PtySnapshot {
                id,
                index,
                locked,
                master_open,
                hung_up,
                pts_unpublished,
                slave_ever_opened,
                session,
                fg_pgrp,
                packet_mode,
                pkt_status,
                pts_mode,
                pts_uid,
                pts_gid,
                termios,
                winsize,
                out_col,
                canon_line,
                slave_ready,
                master_read_buf,
                pending_signals,
            });
        }

        // 6. OpenFileDescriptions
        let ofd_count = d.count(MAX_OPEN_FILES, "open_files")?;
        let mut open_files = Vec::with_capacity(ofd_count.min(256));
        for _ in 0..ofd_count {
            let status_flags = d.u32()?;
            let offset = d.u64()?;
            let target = match d.u8()? {
                1 => OpenFileTarget::MountInode {
                    mount_idx: d.u32()?,
                    ino: d.u64()?,
                    file_kind: d.u16()?,
                },
                6 => OpenFileTarget::ImagePath {
                    path: d.bytes(MAX_PATH_LEN, "image descriptor path")?,
                    file_kind: d.u16()?,
                },
                2 => OpenFileTarget::CharDev {
                    path: d.string(MAX_PATH_LEN, "char_dev path")?,
                    char_dev_tag: d.u64()?,
                },
                3 => {
                    let pipe_idx = d.u32()?;
                    let backend_aux = d.u64()?;
                    let fifo_mount_inode = match d.u8()? {
                        0 => None,
                        1 => Some((d.u32()?, d.u64()?)),
                        t => {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "invalid pipe fifo_mount_inode tag {t}"
                            )));
                        }
                    };
                    OpenFileTarget::Pipe {
                        pipe_idx,
                        backend_aux,
                        fifo_mount_inode,
                    }
                }
                4 => OpenFileTarget::EventFd {
                    eventfd_idx: d.u32()?,
                },
                5 => OpenFileTarget::Epoll {
                    epoll_idx: d.u32()?,
                },
                7 => OpenFileTarget::PtyMaster { pty_idx: d.u32()? },
                8 => {
                    let pty_idx = d.u32()?;
                    let origin = match d.u8()? {
                        0 => PtySlaveOrigin::PtsNode,
                        1 => PtySlaveOrigin::DevTty,
                        2 => PtySlaveOrigin::Peer,
                        t => {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "invalid pty slave origin tag {t}"
                            )));
                        }
                    };
                    OpenFileTarget::PtySlave { pty_idx, origin }
                }
                9 => OpenFileTarget::Opaque {
                    file_kind: d.u16()?,
                    data: d.bytes(MAX_OPAQUE_FILE_DATA_LEN, "opaque file payload")?,
                },
                t => {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "invalid open_file target tag {t}"
                    )));
                }
            };
            open_files.push(OpenFileSnapshot {
                status_flags,
                offset,
                target,
            });
        }

        // 7. FdTables
        let tbl_count = d.count(MAX_FD_TABLES, "fd_tables")?;
        let mut fd_tables = Vec::with_capacity(tbl_count.min(64));
        for _ in 0..tbl_count {
            let table_id = d.u32()?;
            let nofile_limit = d.u32()?;
            let entry_count = d.count(MAX_FDS_PER_TABLE, "fd_table entries")?;
            let mut entries = Vec::with_capacity(entry_count.min(256));
            for _ in 0..entry_count {
                let fd = d.u32()?;
                let ofd_id = d.u32()?;
                let fd_flags = d.u32()?;
                entries.push(FdEntrySnapshot {
                    fd,
                    ofd_id,
                    fd_flags,
                });
            }
            fd_tables.push(FdTableSnapshot {
                table_id,
                nofile_limit,
                entries,
            });
        }

        // 8. Mount device numbers (`FsId`)
        let dev_count = d.count(MAX_MOUNTS, "mount_devs")?;
        let mut mount_devs = Vec::with_capacity(dev_count.min(64));
        for _ in 0..dev_count {
            let mountpoint = d.string(MAX_PATH_LEN, "mount_dev mountpoint")?;
            let dev = d.u64()?;
            mount_devs.push((mountpoint, dev));
        }

        if d.remaining() != 0 {
            return Err(VfsSnapshotError::Corrupt(format!(
                "{} trailing bytes after RVFS0001 payload",
                d.remaining()
            )));
        }

        let snap = Self {
            mounts,
            fs_contexts,
            pipes,
            eventfds,
            epolls,
            pty_next_id,
            ptys,
            open_files,
            fd_tables,
            mount_devs,
        };
        snap.validate()?;
        Ok(snap)
    }
}
