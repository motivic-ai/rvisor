#![forbid(unsafe_code)]

//! VFS core, per-filesystem columnar table sets, mount table, lock-free path walk,
//! open file descriptions, FD table, `FsContext`, and attribute-file framework
//! (`rvisor-kernel-fs`, Package F1).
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

pub mod abi;
pub mod attr;
pub mod fd_table;
pub mod file;
pub mod fs;
pub mod fs_context;
pub mod memfs;
pub mod mount;
pub mod name;
pub mod ops;
pub mod vfs;
pub mod walk;

pub use abi::{
    AT_EMPTY_PATH, AT_FDCWD, AT_REMOVEDIR, AT_SYMLINK_NOFOLLOW, DT_BLK, DT_CHR, DT_DIR, DT_FIFO,
    DT_LNK, DT_REG, DT_SOCK, DT_UNKNOWN, Dirent, FD_CLOEXEC, MAXSYMLINKS, MountFlags, NAME_MAX,
    O_ACCMODE, O_APPEND, O_CLOEXEC, O_CREAT, O_DIRECTORY, O_EXCL, O_NOCTTY, O_NOFOLLOW, O_NONBLOCK,
    O_PATH, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, OpenFlags, PATH_MAX, PollEvents, RENAME_EXCHANGE,
    RENAME_NOREPLACE, S_ALLPERMS, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG,
    S_IFSOCK, S_ISGID, S_ISUID, S_ISVTX, SEEK_CUR, SEEK_END, SEEK_SET, SeekFrom, Stat,
};
pub use attr::{
    AttrContext, AttrFileStore, AttrNotifier, AttrOps, AttrReadMode, AttrTree, DeferredAttrNotify,
    EventCounterAttr, ReadOnlyAttr, ReadWriteAttr, TransactionAttr,
};
pub use fd_table::{AtomicFdSlot, DEFAULT_NOFILE_LIMIT, FdTable, MAX_FD_LIMIT};
pub use file::{
    FileDescDropAction, FileDescHot, FileDescMeta, FileDescPins, FileDescSpec,
    FileDescriptionTable, PinnedFile,
};
pub use fs::{
    BackingEntry, CreateInodeSpec, DENTRY_FLAG_CACHED, DENTRY_FLAG_DEAD, DENTRY_FLAG_EVICTABLE,
    DENTRY_FLAG_LRU_REF, DENTRY_FLAG_MOUNTPOINT, DENTRY_FLAG_PINNED_ROOT, DENTRY_FLAG_UNLINKED,
    DENTRY_PIN_MASK, DentryCold, DentryDirState, EvictionReport, Filesystem, FilesystemConfig,
    FsBacking, FsBudget, FsId, FsMemoryStats, InodeMeta, LockfreeChildLookup, TableMemoryTracker,
};
pub use fs_context::{FsContextState, FsContextTable};
pub use memfs::{DirectoryFileOps, MemFileStore, MemFs, SymlinkFileOps};
pub use mount::{MountMeta, MountTable, PathHandle, PinnedPath};
pub use name::{FROZEN_CHUNK_INLINE, FrozenStrChunk, FrozenStrTable, hash_name, hash_parent_name};
pub use ops::{
    FileKind, FileOpContext, FileOps, FileOpsRegistry, MAX_FILE_KINDS, ReadinessListener,
};
pub use vfs::Vfs;
pub use walk::{LookupFlags, ResolvedParent, WalkStats, lookup_parent, lookup_path};
