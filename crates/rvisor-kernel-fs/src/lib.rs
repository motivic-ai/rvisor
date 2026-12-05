#![forbid(unsafe_code)]

//! VFS core, per-filesystem columnar table sets, mount table, lock-free path walk,
//! open file descriptions, FD table, `FsContext`, attribute-file framework,
//! `tmpfs`, `devfs`, anonymous pipes, `eventfd`, `poll`/`select`/`epoll`, and
//! Unix98 PTY + POSIX line discipline (`rvisor-kernel-fs`).
//!
//! # Architecture overview
//! - **Per-filesystem table sets ([`Filesystem`]):** every mounted filesystem owns its
//!   own `TableSet` (`Table<Dentry>`, `Table<Inode>`, `Table<FrozenStr>`, and per-FS
//!   `ChainedHashTable<Dentry>`) so mounting multiple images never collides local indices
//!   (Hazard A:F7.1). `Header` stores generation parity only; `DentryPin` and `InodePin`
//!   are dense `AtomicU32`s while `DentryLock` and `FileDescription` pins are cache-line
//!   padded per Spike 1.
//! - **Lock-free path walk ([`walk::lookup_path`]):** walks components with zero writes to
//!   intermediate directory cache lines using arm64-safe `SeqLock` hand-over-hand
//!   validation (`child_seq` before `parent_seq`, `rename_seq`, `mount_seq`), falling back
//!   to pinned component walk on concurrent rename/mount/backing misses.
//! - **Cycle-free rename ([`Filesystem::rename`]):** serializes on `LockLevel::FsRename`,
//!   locks `DentryRow`s parent-before-child with ascending-index tie-breaking, and checks
//!   ancestry under `FsRename` (Hazard A:F4 / O:D2.4).
//! - **Memory accounting & dentry evictor ([`TableMemoryTracker`], [`Filesystem::evict_to_budget`]):**
//!   tracks exact `Host`-allocated table bytes and runs a lock-free clock-sweep candidate
//!   scan + row-locked atomic CAS eviction without any hot-path LRU lock (Hazards A:F5.3, O:D2.5).
//! - **Open file descriptions & FD table ([`FileDescriptionTable`], [`FdTable`], [`FsContextTable`]):**
//!   `SparseRadixArray`-backed lock-free `get_and_pin(fd)`, padded `FileDescription` pin
//!   words with atomic external-vs-inflight accounting for `AF_UNIX` `SCM_RIGHTS` GC
//!   (Issue #13, Hazard O:D11.4), and per-[`FileKind`] [`FileOps`] table dispatch.
//! - **Attribute-file framework ([`attr`]):** reusable `show`, `store`, per-open
//!   [`TransactionAttr`], and lock-order-safe [`AttrNotifier`] for `procfs`, `sysfs`,
//!   `cgroupfs`, `/proc/net`, and `/run/rvisor`.
//! - **M2 IPC & virtual filesystems ([`pipe`], [`pty`], [`eventfd`], [`epoll`], [`tmpfs`], [`devfs`]):**
//!   strictly ordered `PipeOrSocket (120) < EpollReady (130) < WaitQueue (150)` with
//!   table-backed `DeferredList` epoll wakeups drained strictly at `held_lock_count() == 0`,
//!   `sandbox_epoch` clone rescan (Hazard A:F9.3), POSIX canonical/raw PTY line discipline
//!   with `/dev/ptmx` + dynamic `/dev/pts/<n>`, quota-capped `tmpfs`, and Rule-H1 `devfs`.

pub mod abi;
pub mod attr;
pub mod cgroupfs;
pub mod devfs;
pub mod direct_fs;
pub mod epoll;
pub mod eventfd;
pub mod extentfs;
pub mod fd_table;
pub mod file;
pub mod fs;
pub mod fs_context;
pub mod lock;
pub mod memfs;
pub mod mount;
pub mod name;
pub mod ops;
pub mod perm;
pub mod pipe;
pub mod procfs;
pub mod pty;
pub mod signalfd;
pub mod snapshot;
pub mod sysfs;
pub mod tmpfs;
pub mod vfs;
pub mod walk;
pub mod watch;

pub use abi::{
    AT_EMPTY_PATH, AT_FDCWD, AT_REMOVEDIR, AT_SYMLINK_NOFOLLOW, DT_BLK, DT_CHR, DT_DIR, DT_FIFO,
    DT_LNK, DT_REG, DT_SOCK, DT_UNKNOWN, Dirent, FD_CLOEXEC, MAXSYMLINKS, MountFlags, NAME_MAX,
    O_ACCMODE, O_APPEND, O_CLOEXEC, O_CREAT, O_DIRECT, O_DIRECTORY, O_EXCL, O_LARGEFILE, O_NOCTTY,
    O_NOFOLLOW, O_NONBLOCK, O_PATH, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, OpenFlags, PATH_MAX,
    PollEvents, RENAME_EXCHANGE, RENAME_NOREPLACE, S_ALLPERMS, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO,
    S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK, S_ISGID, S_ISUID, S_ISVTX, SEEK_CUR, SEEK_END, SEEK_SET,
    SeekFrom, Stat, UtimeSpec, major, makedev, minor,
};
pub use attr::{
    AttrContext, AttrFileStore, AttrNotifier, AttrOps, AttrReadMode, AttrTree, DeferredAttrNotify,
    EventCounterAttr, ReadOnlyAttr, ReadWriteAttr, TransactionAttr,
};
pub use cgroupfs::{
    CgroupConfig, CgroupController, CgroupCpuMax, CgroupFs, CgroupLimit, DEFAULT_CONTROLLERS,
    DEFAULT_CPU_PERIOD_US, MemoryEventKind, MemoryEventsSnapshot, MemoryPressure,
    MemoryPressureLine,
};
pub use devfs::{
    CHAR_DEV_FULL, CHAR_DEV_NULL, CHAR_DEV_PTMX, CHAR_DEV_RANDOM, CHAR_DEV_TTY, CHAR_DEV_URANDOM,
    CHAR_DEV_ZERO, CharDevFileOps, DevFs, char_dev_for_rdev,
};
pub use direct_fs::{
    DirectDirEntry, DirectFileKind, DirectFsHandle, DirectFsOptions, DirectMkdirOptions,
    DirectMvOptions, DirectReadStream, DirectRmOptions, DirectStat, DirectWatchOptions,
    DirectWriteOptions, DirectWriteStream,
};
pub use epoll::{
    EPOLL_CLOEXEC, EPOLL_CTL_ADD, EPOLL_CTL_DEL, EPOLL_CTL_MOD, EPOLLERR, EPOLLET, EPOLLEXCLUSIVE,
    EPOLLHUP, EPOLLIN, EPOLLMSG, EPOLLNVAL, EPOLLONESHOT, EPOLLOUT, EPOLLPRI, EPOLLRDBAND,
    EPOLLRDHUP, EPOLLRDNORM, EPOLLWAKEUP, EPOLLWRBAND, EPOLLWRNORM, EpollEvent, EpollRegistry,
    EpollWaitOutcome, MAX_EPOLL_NESTING_DEPTH, PollFd, PollOutcome, SelectReady, poll_fds,
    select_fds,
};
pub use eventfd::{
    EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE, EVENTFD_MAX_COUNTER, EventFd, EventFdStore,
};
pub use extentfs::{
    DEFAULT_MAX_COPYUP_EXTENT_SIZE, DEFAULT_READAHEAD_PAGES, EXTENT_ROOT_INO, ExtentDataChange,
    ExtentDirChange, ExtentFileStore, ExtentFs, ExtentFsConfig, ExtentFsStats, ExtentImageSource,
    ExtentInodeChange, ExtentOverlayChanges, ExtentOverlayPaths, FileContentHost, ImageBlobId,
    ImageDirEntry, ImageExtentDesc, ImageInodeInfo, MemoryImageBuilder, MemoryImageSource,
    StandaloneFileContentHost,
};
pub use fd_table::{AtomicFdSlot, DEFAULT_NOFILE_LIMIT, FdTable, MAX_FD_LIMIT};
pub use file::{
    ExternalPin, FileDescDropAction, FileDescHot, FileDescMeta, FileDescPins, FileDescSpec,
    FileDescriptionTable, FileReleaseHook, GcCandidateHook, GcKill, PinnedFile, PollPin,
};
pub use fs::{
    BackingAttrs, BackingEntry, BackingMetaExtra, BackingSetattr, CreateInodeSpec,
    DENTRY_FLAG_CACHED, DENTRY_FLAG_DEAD, DENTRY_FLAG_EVICTABLE, DENTRY_FLAG_LRU_REF,
    DENTRY_FLAG_MOUNTPOINT, DENTRY_FLAG_PARENT_PINNED, DENTRY_FLAG_PINNED_ROOT,
    DENTRY_FLAG_UNLINKED, DENTRY_PIN_MASK, DentryCold, DentryDirState, EvictionReport, Filesystem,
    FilesystemConfig, FsBacking, FsBudget, FsId, FsMemoryStats, FsUsage, InodeMeta,
    LockfreeChildLookup, MagicLink, Revalidated, TableMemoryTracker,
};
pub use fs_context::{FsContextState, FsContextTable};
pub use lock::{
    EDEADLK, ENOLCK, EOVERFLOW, F_GETLK, F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW, F_RDLCK, F_SETLK,
    F_SETLKW, F_UNLCK, F_WRLCK, FLOCK_LEN, FileLockBackend, FileLockOutcome, FileLockTarget,
    FileLocks, Flock, LOCK_EOF, LOCK_EX, LOCK_MAND, LOCK_NB, LOCK_SH, LOCK_UN, LockKey, LockOwner,
    LockRange, LockWaker, MAX_LOCK_RECORDS, RangeLock, RangeLocks, RangeRequest,
    UnsupportedFileLockBackend,
};
pub use memfs::{DirectoryFileOps, MemFileStore, MemFs, SymlinkFileOps, dir_cookie};
pub use mount::{MountInfo, MountMeta, MountTable, PathHandle, PinnedPath};
pub use name::{FROZEN_CHUNK_INLINE, FrozenStrChunk, FrozenStrTable, hash_name, hash_parent_name};
pub use ops::{
    CallerFile, FileKind, FileOpContext, FileOps, FileOpsRegistry, GuestMemoryIo, IoctlFileContext,
    MAX_FILE_KINDS, MmapRequest, PinnedBacking, ReadinessListener,
};
pub use perm::{DacCred, MAY_EXEC, MAY_READ, MAY_WRITE, clear_suid_sgid_bits};
pub use pipe::{
    DEFAULT_PIPE_CAPACITY, F_GETPIPE_SZ, F_SETPIPE_SZ, MAX_PIPE_CAPACITY, MIN_PIPE_CAPACITY,
    PIPE_BUF, PIPE_END_BOTH, PIPE_END_READ, PIPE_END_WRITE, Pipe, PipeStore,
};
pub use procfs::{
    CurrentTgidFn, DEFAULT_PROC_VERSION, DEFAULT_PROCFS_MAX_CACHED_DENTRIES,
    DefaultProcSystemStats, MAX_PROC_FD, ProcArch, ProcFs, ProcFsConfig, ProcLimits, ProcMemory,
    ProcMemorySnapshot, ProcMountsProvider, ProcProcessInfo, ProcProcessProvider,
    ProcProcessRegistry, ProcRlimit, ProcSystemStats, ProcTgidGuard, ProcVmaInfo,
    VfsMountsProvider, current_proc_tgid, enter_proc_tgid, with_proc_tgid,
};
pub use pty::{
    B38400, CREAD, CS8, DevPtsFs, ECHO, ECHOCTL, ECHOE, ECHOK, ECHOKE, ECHONL, FIONREAD, HUPCL,
    ICANON, ICRNL, IEXTEN, IGNCR, INLCR, ISIG, IUTF8, IXOFF, IXON, LineDiscipline, NCCS, NOFLSH,
    OCRNL, ONLCR, ONLRET, ONOCR, OPOST, PTY_BUF_CAPACITY, PTY_CANON_LINE_MAX, PTY_MODEM_BITS, Pty,
    PtyIoctl, PtyIoctlResult, PtyMasterFileOps, PtyRegistry, PtySignalEvent, PtySignalSink,
    PtySlaveFileOps, TCFLSH, TCGETS, TCGETS2, TCSBRK, TCSBRKP, TCSETS, TCSETS2, TCSETSF, TCSETSF2,
    TCSETSW, TCSETSW2, TCXONC, TIOCEXCL, TIOCGETD, TIOCGPGRP, TIOCGPKT, TIOCGPTLCK, TIOCGPTN,
    TIOCGPTPEER, TIOCGSID, TIOCGWINSZ, TIOCM_CAR, TIOCM_CTS, TIOCM_DSR, TIOCM_DTR, TIOCM_LE,
    TIOCM_RTS, TIOCMGET, TIOCNOTTY, TIOCNXCL, TIOCOUTQ, TIOCPKT, TIOCPKT_DATA, TIOCPKT_FLUSHREAD,
    TIOCPKT_FLUSHWRITE, TIOCSCTTY, TIOCSPGRP, TIOCSPTLCK, TIOCSTI, TIOCSWINSZ, TIOCVHANGUP, TOSTOP,
    Termios, UNIX98_PTY_SLAVE_MAJOR, VDISCARD, VEOF, VEOL, VEOL2, VERASE, VINTR, VKILL, VLNEXT,
    VMIN, VQUIT, VREPRINT, VSTART, VSTOP, VSUSP, VSWTC, VTIME, VWERASE, Winsize,
};
pub use rvisor_kernel_mm::{DeviceIo, DeviceMapping};
pub use signalfd::{
    SFD_CLOEXEC, SFD_NONBLOCK, SIGNALFD_SIGINFO_SIZE, SignalFd, SignalFdStore,
    encode_signalfd_siginfo,
};
pub use snapshot::{
    DirChildSnapshot, EpollInterestEntry, EpollSnapshot, EventFdSnapshot, FdEntrySnapshot,
    FdTableSnapshot, FsContextSnapshot, InodePayload, InodeSnapshot, MountFsKind, MountSnapshot,
    OpenFileSnapshot, OpenFileTarget, PipeSnapshot, PtySignalEventSnapshot, PtySlaveOrigin,
    PtySlaveRecordSnapshot, PtySnapshot, RestoredVfsState, VFS_SNAPSHOT_MAGIC,
    VFS_SNAPSHOT_VERSION, VfsSnapshot, VfsSnapshotError,
};
pub use sysfs::{SysFs, SysFsConfig, format_cpu_list};
pub use tmpfs::{
    DEFAULT_TMPFS_MAX_BYTES, DEFAULT_TMPFS_MAX_INODES, TmpFs, TmpFsConfig, TmpFsStats,
};
pub use vfs::Vfs;
pub use walk::{
    LookupFlags, ResolvedParent, WalkStats, lookup_parent, lookup_parent_with_cred,
    lookup_parent_with_flags, lookup_path, lookup_path_with_cred,
};
pub use watch::{
    DEFAULT_WATCH_CAPACITY, FsWatchEvent, FsWatchEventKind, FsWatchRegistry, FsWatchSubscription,
    MAX_WATCH_CAPACITY, MIN_WATCH_CAPACITY, WatchRecvError, join_watch_path, normalize_watch_path,
    path_matches_watch,
};
