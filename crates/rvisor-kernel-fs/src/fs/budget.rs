use super::Filesystem;
use crate::abi::{S_IFCHR, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use crate::ops::FileKind;
use rvisor_kernel_core::kind::{Dentry, FileContent};
use rvisor_kernel_table::{Handle, SeqStamp, TableConfig};
use std::sync::{Arc, RwLock, Weak};

// ---------------------------------------------------------------------------
// Table memory accounting & budget (Hazard A:F5.3)
// ---------------------------------------------------------------------------

/// Configurable memory / entry limits for a [`Filesystem`] or sandbox.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FsBudget {
    /// Maximum cached live dentries before eviction triggers (`None` = unlimited).
    pub max_dentries: Option<usize>,
    /// Maximum `Host`-allocated table bytes before eviction triggers (`None` = unlimited).
    pub max_bytes: Option<usize>,
}

/// Snapshot of `Host`-backed table memory used by a [`Filesystem`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FsMemoryStats {
    pub dentry_live_rows: usize,
    pub dentry_bytes: usize,
    pub inode_live_rows: usize,
    pub inode_bytes: usize,
    pub string_live_rows: usize,
    pub string_bytes: usize,
    pub hash_bytes: usize,
}

impl FsMemoryStats {
    /// Total `Host`-allocated bytes across all tables and the child hash table.
    #[inline]
    pub const fn total_bytes(&self) -> usize {
        self.dentry_bytes + self.inode_bytes + self.string_bytes + self.hash_bytes
    }
}

/// Result summary returned by a dentry eviction pass.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct EvictionReport {
    pub evicted_dentries: usize,
    pub evicted_inodes: usize,
    pub skipped_pinned: usize,
    pub skipped_non_leaf: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
}

/// Sandbox-wide table memory tracker aggregating all mounted [`Filesystem`]s
/// (Hazard A:F5.3).
pub struct TableMemoryTracker {
    filesystems: RwLock<Vec<Weak<Filesystem>>>,
    budget: RwLock<FsBudget>,
}

impl TableMemoryTracker {
    pub fn new(budget: FsBudget) -> Arc<Self> {
        Arc::new(Self {
            filesystems: RwLock::new(Vec::new()),
            budget: RwLock::new(budget),
        })
    }

    pub fn register(&self, fs: &Arc<Filesystem>) {
        let mut list = self.filesystems.write().unwrap();
        list.retain(|w| w.strong_count() > 0);
        if !list.iter().any(|w| w.ptr_eq(&Arc::downgrade(fs))) {
            list.push(Arc::downgrade(fs));
        }
    }

    pub fn set_budget(&self, budget: FsBudget) {
        *self.budget.write().unwrap() = budget;
    }

    pub fn budget(&self) -> FsBudget {
        *self.budget.read().unwrap()
    }

    /// Aggregate memory statistics across all currently live registered filesystems.
    pub fn total_stats(&self) -> FsMemoryStats {
        let list = self.filesystems.read().unwrap();
        let mut acc = FsMemoryStats::default();
        for weak in list.iter() {
            if let Some(fs) = weak.upgrade() {
                let s = fs.memory_stats();
                acc.dentry_live_rows += s.dentry_live_rows;
                acc.dentry_bytes += s.dentry_bytes;
                acc.inode_live_rows += s.inode_live_rows;
                acc.inode_bytes += s.inode_bytes;
                acc.string_live_rows += s.string_live_rows;
                acc.string_bytes += s.string_bytes;
                acc.hash_bytes += s.hash_bytes;
            }
        }
        acc
    }

    pub fn total_bytes(&self) -> usize {
        self.total_stats().total_bytes()
    }

    pub fn is_over_budget(&self) -> bool {
        let budget = self.budget();
        let stats = self.total_stats();
        if let Some(max_d) = budget.max_dentries
            && stats.dentry_live_rows > max_d
        {
            return true;
        }
        if let Some(max_b) = budget.max_bytes
            && stats.total_bytes() > max_b
        {
            return true;
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Configuration for creating a Filesystem
// ---------------------------------------------------------------------------

/// Configuration knobs for constructing a [`Filesystem`].
#[derive(Clone, Debug)]
pub struct FilesystemConfig {
    pub fs_type: &'static str,
    pub dentry_table: TableConfig,
    pub inode_table: TableConfig,
    pub string_table: TableConfig,
    /// Power-of-two bucket count for the per-FS `ChainedHashTable<Dentry>`.
    pub hash_buckets: usize,
    /// Power-of-two shard count for bucket locks.
    pub hash_lock_shards: usize,
    /// Optional per-FS memory / dentry budget.
    pub budget: FsBudget,
    /// Whether newly created dentries default to evictable (true for backing-store caches,
    /// false for pure in-memory filesystems like tmpfs/memfs).
    pub default_evictable: bool,
}

impl Default for FilesystemConfig {
    fn default() -> Self {
        Self {
            fs_type: "memfs",
            dentry_table: TableConfig::default(),
            inode_table: TableConfig::default(),
            string_table: TableConfig::default(),
            hash_buckets: 4096,
            hash_lock_shards: 64,
            budget: FsBudget::default(),
            default_evictable: false,
        }
    }
}

impl FilesystemConfig {
    /// Compact configuration for small filesystems (e.g. procfs/sysfs/tests).
    pub fn compact(fs_type: &'static str) -> Self {
        Self {
            fs_type,
            dentry_table: TableConfig::small(),
            inode_table: TableConfig::small(),
            string_table: TableConfig::small(),
            hash_buckets: 256,
            hash_lock_shards: 16,
            budget: FsBudget::default(),
            default_evictable: false,
        }
    }
}

/// Parameters for creating a new inode + dentry entry.
#[derive(Clone, Debug)]
pub struct CreateInodeSpec {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub file_kind: FileKind,
    pub backend_id: u64,
    pub size: u64,
    pub symlink_target: Option<Vec<u8>>,
    pub evictable: Option<bool>,
    pub explicit_ino: Option<u64>,
    /// Optional `rvisor-kernel-mm` `FileContent` published atomically on inode allocation.
    pub content: Handle<FileContent>,
}

impl CreateInodeSpec {
    pub fn regular(mode_perms: u32, backend_id: u64) -> Self {
        Self {
            mode: S_IFREG | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::REGULAR,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: None,
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    pub fn directory(mode_perms: u32) -> Self {
        Self {
            mode: S_IFDIR | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::DIRECTORY,
            backend_id: 0,
            size: 0,
            symlink_target: None,
            evictable: None,
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    pub fn symlink(target: Vec<u8>) -> Self {
        let len = target.len() as u64;
        Self {
            mode: S_IFLNK | 0o777,
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::SYMLINK,
            backend_id: 0,
            size: len,
            symlink_target: Some(target),
            evictable: None,
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    /// A `mknod(2)` FIFO, socket or device node: `mode` carries type and permissions.
    /// Character devices open as the device `rdev` names; FIFOs open a pipe.
    pub fn special(mode: u32, rdev: u64) -> Self {
        let file_kind = match mode & S_IFMT {
            S_IFCHR => FileKind::CHAR_DEV,
            crate::abi::S_IFIFO => FileKind::PIPE,
            crate::abi::S_IFSOCK => FileKind::UNIX_SOCKET,
            _ => FileKind::UNKNOWN,
        };
        Self {
            mode,
            uid: 0,
            gid: 0,
            rdev,
            file_kind,
            backend_id: 0,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }

    pub fn char_dev(mode_perms: u32, rdev: u64, file_kind: FileKind, backend_id: u64) -> Self {
        Self {
            mode: S_IFCHR | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev,
            file_kind,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: None,
            content: Handle::INVALID,
        }
    }
}

/// Outcome of a lock-free single-component child lookup.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LockfreeChildLookup {
    /// Child found together with its opening `SeqStamp` (sampled BEFORE validating parent).
    Found {
        dentry: Handle<Dentry>,
        seq_stamp: SeqStamp,
    },
    /// Authoritatively absent in the dentry cache (and no concurrent rename invalidated scan).
    NotFound,
    /// Concurrent rename / dentry mutation detected — caller must retry or fall back to pinned walk.
    Retry,
}
