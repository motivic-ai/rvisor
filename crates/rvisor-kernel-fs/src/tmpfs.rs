//! Size- and inode-capped writable in-memory filesystem (`tmpfs`) layered on
//! [`Filesystem`] and [`MemFileStore`].
//!
//! Enforces configurable `max_bytes` and `max_inodes` quotas (returning `Errno::ENOSPC`
//! before allocating beyond capacity) across all VFS operations — regular files,
//! directories, symlinks, hard links, rename, truncate, `fstat`, `chmod`, `utimens`,
//! and open-but-unlinked file reclamation.

use core::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Dentry, Inode};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};

use crate::abi::{S_ALLPERMS, S_IFDIR};
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig, FsBacking, FsUsage};
use crate::memfs::MemFileStore;
use crate::ops::FileKind;

/// Default `tmpfs` byte cap (`64 MiB`).
pub const DEFAULT_TMPFS_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// What `statfs` reports free on a TmpFs without a byte limit (half of the 512 MiB
/// `/proc/meminfo` reports by default, Linux's default tmpfs size), so `df` lists it.
const UNLIMITED_REPORTED_FREE_BYTES: u64 = 256 * 1024 * 1024;
/// What `statfs` reports free on a TmpFs without an inode limit.
const UNLIMITED_REPORTED_FREE_INODES: u64 = 65_536;

/// Default `tmpfs` inode cap (`65,536` inodes including root).
pub const DEFAULT_TMPFS_MAX_INODES: u64 = 65_536;

/// Configuration limits and permissions for a [`TmpFs`] mount.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TmpFsConfig {
    /// Maximum total regular-file content bytes (`None` = unlimited).
    pub max_bytes: Option<u64>,
    /// Maximum live inodes including the root directory (`None` = unlimited).
    pub max_inodes: Option<u64>,
    /// Permission bits for the root directory (default `0o1777`, sticky `/tmp`).
    pub root_mode: u32,
}

impl Default for TmpFsConfig {
    fn default() -> Self {
        Self {
            max_bytes: Some(DEFAULT_TMPFS_MAX_BYTES),
            max_inodes: Some(DEFAULT_TMPFS_MAX_INODES),
            root_mode: 0o1777,
        }
    }
}

impl TmpFsConfig {
    /// Construct a [`TmpFsConfig`] with explicit byte and inode caps (`root_mode = 0o1777`).
    pub const fn with_limits(max_bytes: Option<u64>, max_inodes: Option<u64>) -> Self {
        Self {
            max_bytes,
            max_inodes,
            root_mode: 0o1777,
        }
    }
}

/// Live quota and memory-usage snapshot for a [`TmpFs`] mount.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TmpFsStats {
    pub used_bytes: u64,
    pub max_bytes: Option<u64>,
    pub used_inodes: u64,
    pub max_inodes: Option<u64>,
    pub table_bytes: usize,
}

struct TmpFsBacking {
    store: Arc<MemFileStore>,
    used_bytes: AtomicU64,
    used_inodes: AtomicU64,
    max_bytes: Option<u64>,
    max_inodes: Option<u64>,
}

impl TmpFsBacking {
    fn new(store: Arc<MemFileStore>, config: TmpFsConfig) -> Arc<Self> {
        Arc::new(Self {
            store,
            used_bytes: AtomicU64::new(0),
            // Root directory occupies 1 inode (matching Linux `tmpfs` `statfs`).
            used_inodes: AtomicU64::new(1),
            max_bytes: config.max_bytes,
            max_inodes: config.max_inodes,
        })
    }

    fn sub_bytes(&self, amount: u64) {
        if amount == 0 {
            return;
        }
        let mut cur = self.used_bytes.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_sub(amount);
            match self.used_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }
}

impl FsBacking for TmpFsBacking {
    fn supports_lookup_miss(&self) -> bool {
        false
    }

    fn usage(&self) -> FsUsage {
        let left = |max: Option<u64>, used: &AtomicU64, unlimited_free: u64| {
            let used = used.load(Ordering::Acquire);
            let max = max.unwrap_or(used.saturating_add(unlimited_free));
            (max, max.saturating_sub(used))
        };
        let (total_bytes, free_bytes) = left(
            self.max_bytes,
            &self.used_bytes,
            UNLIMITED_REPORTED_FREE_BYTES,
        );
        let (total_inodes, free_inodes) = left(
            self.max_inodes,
            &self.used_inodes,
            UNLIMITED_REPORTED_FREE_INODES,
        );
        FsUsage {
            total_bytes,
            free_bytes,
            total_inodes,
            free_inodes,
        }
    }

    fn try_reserve_inode(&self) -> Result<(), Errno> {
        let mut cur = self.used_inodes.load(Ordering::Acquire);
        loop {
            if let Some(max) = self.max_inodes
                && cur >= max
            {
                return Err(Errno::ENOSPC);
            }
            let next = cur.checked_add(1).ok_or(Errno::ENOSPC)?;
            match self.used_inodes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    fn release_inode_reservation(&self) {
        let mut cur = self.used_inodes.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_sub(1);
            match self.used_inodes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    fn adjust_bytes(&self, delta: i64) -> Result<(), Errno> {
        if delta == 0 {
            return Ok(());
        }
        if delta > 0 {
            let add = delta as u64;
            let mut cur = self.used_bytes.load(Ordering::Acquire);
            loop {
                let next = cur.checked_add(add).ok_or(Errno::ENOSPC)?;
                if let Some(max) = self.max_bytes
                    && next > max
                {
                    return Err(Errno::ENOSPC);
                }
                match self.used_bytes.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return Ok(()),
                    Err(actual) => cur = actual,
                }
            }
        } else {
            self.sub_bytes(delta.unsigned_abs());
            Ok(())
        }
    }

    fn on_inode_free_with_thread(
        &self,
        thread: &RegisteredThread,
        _ino: u64,
        _inode: Handle<Inode>,
        file_kind: FileKind,
        backend_id: u64,
        _nlink: u32,
    ) {
        self.release_inode_reservation();
        if file_kind == FileKind::REGULAR {
            self.sub_bytes(self.store.remove_buffer(thread, backend_id));
        }
    }

    fn tmpfs_limits(&self) -> Option<(Option<u64>, Option<u64>)> {
        Some((self.max_bytes, self.max_inodes))
    }
}

/// Mountable size- and inode-bounded writable in-memory filesystem (`tmpfs`).
pub struct TmpFs {
    fs: Arc<Filesystem>,
    backing: Arc<TmpFsBacking>,
    store: Arc<MemFileStore>,
}

impl TmpFs {
    /// Construct a new [`TmpFs`] with quota configuration `config`.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        config: TmpFsConfig,
        store: Arc<MemFileStore>,
    ) -> Result<Self, Errno> {
        if config.max_inodes == Some(0) {
            return Err(Errno::ENOSPC);
        }
        let backing = TmpFsBacking::new(Arc::clone(&store), config);
        // Small table chunks/magazines with the default child hash: every sandbox mounts
        // three tmpfs instances (`/`, `/tmp`, `/dev/shm`), so per-mount setup cost matters.
        let fs_cfg = FilesystemConfig {
            hash_buckets: FilesystemConfig::default().hash_buckets,
            hash_lock_shards: FilesystemConfig::default().hash_lock_shards,
            ..FilesystemConfig::compact("tmpfs")
        };
        let fs = Filesystem::new(
            quiescence,
            thread,
            fs_cfg,
            Some(Arc::clone(&backing) as Arc<dyn FsBacking>),
        )
        .map_err(HostError::to_errno)?;

        let root_mode = S_IFDIR | (config.root_mode & S_ALLPERMS);
        let _ = fs.update_inode_meta(fs.root_inode(), |m| {
            m.mode = root_mode;
        });

        Ok(Self { fs, backing, store })
    }

    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Current file-content byte usage accounted against `max_bytes`.
    #[inline]
    pub fn used_bytes(&self) -> u64 {
        self.backing.used_bytes.load(Ordering::Acquire)
    }

    /// Current live inode count (including root) accounted against `max_inodes`.
    #[inline]
    pub fn used_inodes(&self) -> u64 {
        self.backing.used_inodes.load(Ordering::Acquire)
    }

    #[inline]
    pub fn max_bytes(&self) -> Option<u64> {
        self.backing.max_bytes
    }

    #[inline]
    pub fn max_inodes(&self) -> Option<u64> {
        self.backing.max_inodes
    }

    /// Snapshot combined byte, inode, and table memory statistics.
    pub fn stats(&self) -> TmpFsStats {
        TmpFsStats {
            used_bytes: self.used_bytes(),
            max_bytes: self.backing.max_bytes,
            used_inodes: self.used_inodes(),
            max_inodes: self.backing.max_inodes,
            table_bytes: self.fs.table_bytes(),
        }
    }

    /// Convenience helper to create a regular file with initial byte contents while
    /// enforcing both `max_bytes` and `max_inodes`.
    pub fn create_file_with_bytes(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
        mode_perms: u32,
        contents: &[u8],
    ) -> Result<(Handle<Dentry>, Handle<Inode>), Errno> {
        let len_i64 = i64::try_from(contents.len()).map_err(|_| Errno::EFBIG)?;
        self.backing.adjust_bytes(len_i64)?;
        let backend_id = self.store.alloc_buffer();
        let mut spec = CreateInodeSpec::regular(mode_perms, backend_id);
        spec.size = contents.len() as u64;
        let res = self
            .store
            .write_initial(backend_id, contents)
            .and_then(|()| self.fs.create_entry(thread, parent, name, &spec, false));
        if res.is_err() {
            self.backing
                .sub_bytes(self.store.remove_buffer(thread, backend_id));
        }
        res
    }

    /// Convenience helper to create a subdirectory under `parent`.
    pub fn create_dir(
        &self,
        thread: &RegisteredThread,
        parent: Handle<Dentry>,
        name: &[u8],
        mode_perms: u32,
    ) -> Result<(Handle<Dentry>, Handle<Inode>), Errno> {
        let spec = CreateInodeSpec::directory(mode_perms);
        self.fs.create_entry(thread, parent, name, &spec, false)
    }
}
