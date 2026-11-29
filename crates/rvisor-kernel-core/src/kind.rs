//! Marker types for every kernel object kind.
//!
//! Defining these zero-sized markers in `rvisor-kernel-core` lets lower kernel
//! crates hold typed `Handle<K>` references to higher object kinds (for example,
//! a task row holding a handle to an `AddressSpace` or `FdTable`) without
//! introducing upward crate dependencies.
//!
//! Shared-ownership reference counting is restricted to a closed set of kinds
//! (`IS_COUNTED == true`); adding a new counted kind requires review.

/// Trait implemented by every zero-sized kernel object kind marker.
pub trait ObjectKind: Copy + Clone + Eq + PartialEq + core::fmt::Debug + 'static {
    /// Stable numeric identifier for table schema metadata and diagnostics.
    const KIND_ID: u16;
    /// Human-readable kind name.
    const NAME: &'static str;
    /// Whether this kind belongs to the closed set of reference-counted shared objects.
    const IS_COUNTED: bool;
}

macro_rules! define_kind {
    ($(#[$meta:meta])* $name:ident, $id:expr, $label:expr, $counted:expr) => {
        $(#[$meta])*
        #[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
        pub struct $name;

        impl ObjectKind for $name {
            const KIND_ID: u16 = $id;
            const NAME: &'static str = $label;
            const IS_COUNTED: bool = $counted;
        }
    };
}

define_kind!(
    /// Guest execution thread (`Task` row).
    Task, 1, "task", false
);
define_kind!(
    /// Process / thread group owning tasks and pending group signals.
    ThreadGroup, 2, "thread_group", false
);
define_kind!(
    /// Shareable signal handler table (`CLONE_SIGHAND`). Counted.
    SignalHandlers, 3, "signal_handlers", true
);
define_kind!(
    /// Guest virtual address space. Counted.
    AddressSpace, 4, "address_space", true
);
define_kind!(
    /// Single virtual memory area mapping inside an address space.
    Mapping, 5, "mapping", false
);
define_kind!(
    /// File backing content (extent map, size, and reverse mapping set).
    FileContent, 6, "file_content", false
);
define_kind!(
    /// Contiguous run of memory frames (counted by range, not handle).
    Extent, 7, "extent", false
);
define_kind!(
    /// Wait entry linked into a wait queue (task, epoll, or async wake kind).
    WaitEntry, 8, "wait_entry", false
);
define_kind!(
    /// Wait queue attached to a waitable kernel object.
    WaitQueue, 9, "wait_queue", false
);
define_kind!(
    /// Open file description (`struct file`). Counted.
    FileDescription, 10, "file_description", true
);
define_kind!(
    /// Process file descriptor table. Counted.
    FdTable, 11, "fd_table", true
);
define_kind!(
    /// Directory tree entry (owned by tree + external pin word, not refcounted).
    Dentry, 12, "dentry", false
);
define_kind!(
    /// Filesystem inode (freed when both pins and link count reach zero). Counted.
    Inode, 13, "inode", true
);
define_kind!(
    /// Mounted filesystem instance node. Counted.
    Mount, 14, "mount", true
);
define_kind!(
    /// Superblock / filesystem instance owning its own local table set. Counted.
    Filesystem, 15, "filesystem", true
);
define_kind!(
    /// Task filesystem context (root, cwd, umask). Counted.
    FsContext, 16, "fs_context", true
);
define_kind!(
    /// Kernel namespace object (mount, pid, uts, ipc, net, user). Counted.
    Namespace, 17, "namespace", true
);
define_kind!(
    /// Immutable task credentials (uid/gid/capabilities). Counted.
    Credentials, 18, "credentials", true
);
define_kind!(
    /// Shared-memory segment (SysV / POSIX shm). Counted.
    ShmSegment, 19, "shm_segment", true
);
define_kind!(
    /// Unix domain socket endpoint. Counted.
    UnixEndpoint, 20, "unix_endpoint", true
);
define_kind!(
    /// Frozen immutable string/path component row.
    FrozenStr, 21, "frozen_str", false
);
