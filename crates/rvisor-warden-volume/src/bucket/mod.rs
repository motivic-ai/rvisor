//! Cloud-bucket VFS [`Filesystem`] adapter ([`BucketFs`]) for `rvisor-kernel-fs`.
//!
//! Supports both V1 read-only mounts (pinned range reads via [`BucketBackend::resolve_range`],
//! bounded-TTL metadata caching, virtual directory trees, zero torn reads) and V2 read/write
//! mounts (local sequential/append staging with `fsync` / `close` whole-object commit,
//! `unlink`, virtual `mkdir`/`rmdir`, and explicit `Errno::EOPNOTSUPP` on unsupported
//! operations such as mid-file random writes, non-zero truncates, symlinks, and renames).

pub mod backend;
mod backing;
mod file_ops;
pub mod pager;
pub mod snapshot;
pub mod staging;
#[cfg(test)]
mod tests;

use core::sync::atomic::{AtomicU32, Ordering};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_fs::{
    FileKind as FsFileKind, Filesystem, FilesystemConfig, FsBacking, MountFlags, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};

pub use backend::{
    BucketBackend, BucketError, BucketListEntry, BucketListPage, BucketObjectMeta, BucketPin,
    MemoryBucketBackend, ResolvedBucketRange,
};
use backing::{BucketFsBacking, BucketFsState};
pub use file_ops::BucketFsRegistry;
pub use pager::{
    DEFAULT_PAGER_LIST_MAX_KEYS, MAX_OP_RETRIES_AFTER_RECONNECT, PagerBucketBackend,
    PagerBucketReconnectConfig,
};
pub use snapshot::{
    BUCKET_MOUNT_SNAPSHOT_MAGIC, BUCKET_MOUNT_SNAPSHOT_VERSION, BucketMountSnapshot,
    BucketSnapshotError,
};
pub use staging::StagedWriteHandle;

/// Non-colliding custom [`rvisor_kernel_fs::FileKind`] for cloud-bucket regular files.
///
/// Verified non-colliding with console (`+0`), nvidia (`+16`), dxg (`+17`), and
/// `VOLUME_FILE_KIND` (`+20`).
pub const BUCKET_FILE_KIND: FsFileKind = FsFileKind(FsFileKind::CUSTOM_BASE + 21);

/// Default filesystem type label reported for mounted [`BucketFs`] instances.
pub const DEFAULT_BUCKET_FS_TYPE: &str = "rvisor-bucket";

/// Default bounded TTL for cached bucket object/directory metadata.
pub const DEFAULT_BUCKET_METADATA_TTL: Duration = Duration::from_secs(5);

/// Bit shift placing the 24-bit `mount_id` into `InodeMeta::backend_id`.
const MOUNT_ID_SHIFT: u32 = 40;

/// Mask covering the 40-bit per-mount local backend token.
const LOCAL_TOKEN_MASK: u64 = (1u64 << MOUNT_ID_SHIFT) - 1;

/// Global monotonic allocator for [`BucketFs`] mount IDs (`1..2^24`).
static NEXT_BUCKET_MOUNT_ID: AtomicU32 = AtomicU32::new(1);

// ---------------------------------------------------------------------------
// Path / prefix / time helpers
// ---------------------------------------------------------------------------

/// Normalize a bucket mount prefix into either `""` (bucket root) or `"a/b/"`
/// (no leading slashes, collapsed duplicate slashes, single trailing slash).
pub fn normalize_bucket_prefix(raw: &str) -> String {
    let parts: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        String::new()
    } else {
        let mut out = parts.join("/");
        out.push('/');
        out
    }
}

pub(super) fn child_file_key(parent_dir_key: &str, name: &str) -> String {
    let mut out = String::with_capacity(parent_dir_key.len() + name.len());
    out.push_str(parent_dir_key);
    out.push_str(name);
    out
}

pub(super) fn child_dir_key(parent_dir_key: &str, name: &str) -> String {
    let mut out = String::with_capacity(parent_dir_key.len() + name.len() + 1);
    out.push_str(parent_dir_key);
    out.push_str(name);
    out.push('/');
    out
}

/// Extract the immediate child component name of `candidate` under `dir_key`, if any.
pub(super) fn immediate_child_name<'a>(
    dir_key: &str,
    candidate: &'a str,
    is_dir: bool,
) -> Option<&'a str> {
    let rest = candidate.strip_prefix(dir_key)?;
    let trimmed = if is_dir {
        rest.strip_suffix('/')?
    } else {
        rest
    };
    if trimmed.is_empty() || trimmed.contains('/') {
        return None;
    }
    Some(trimmed)
}

pub(super) fn pack_backend_id(mount_id: u32, local_token: u64) -> u64 {
    (u64::from(mount_id) << MOUNT_ID_SHIFT) | (local_token & LOCAL_TOKEN_MASK)
}

pub(super) fn unpack_mount_id(backend_id: u64) -> u32 {
    (backend_id >> MOUNT_ID_SHIFT) as u32
}

pub(super) fn ms_to_ns(unix_ms: u64) -> u64 {
    unix_ms.saturating_mul(1_000_000)
}

pub(super) fn now_unix_ms() -> u64 {
    rvisor_kernel_core::host().realtime_nanos() / 1_000_000
}

fn host_err_to_errno(err: HostError) -> Errno {
    match err {
        HostError::OutOfMemory => Errno::ENOMEM,
        _ => Errno::EIO,
    }
}

// ---------------------------------------------------------------------------
// Config, stats, BucketFs & BucketFsHandle
// ---------------------------------------------------------------------------

/// Configuration for constructing a [`BucketFs`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BucketFsConfig {
    /// Worker pager grant ID authorizing access to this bucket.
    pub grant_id: u32,
    /// Optional key prefix within the bucket (normalized automatically).
    pub prefix: String,
    /// When `true` (V1), all write and namespace mutation operations return `Errno::EROFS`.
    pub read_only: bool,
    /// Bounded TTL for cached object/directory metadata (default 5s).
    pub metadata_ttl: Duration,
    /// Optional byte cap per locally staged V2 write handle.
    pub max_staging_bytes: Option<u64>,
    /// Optional host directory for V2 staging files (defaults to `tempfile::tempfile()`).
    pub staging_dir: Option<PathBuf>,
    /// POSIX permission bits for regular files (default `0o444` RO / `0o644` RW).
    pub file_mode: u32,
    /// POSIX permission bits for virtual directories (default `0o555` RO / `0o755` RW).
    pub dir_mode: u32,
    /// Filesystem type name reported by [`Filesystem::fs_type`].
    pub fs_type: &'static str,
    /// When `true`, uses compact [`FilesystemConfig::compact`] table sizes.
    pub compact_tables: bool,
}

impl BucketFsConfig {
    /// Construct a V1 read-only mount configuration (`file_mode = 0o444`, `dir_mode = 0o555`).
    pub fn read_only(grant_id: u32, prefix: impl Into<String>) -> Self {
        Self {
            grant_id,
            prefix: prefix.into(),
            read_only: true,
            metadata_ttl: DEFAULT_BUCKET_METADATA_TTL,
            max_staging_bytes: None,
            staging_dir: None,
            file_mode: 0o444,
            dir_mode: 0o555,
            fs_type: DEFAULT_BUCKET_FS_TYPE,
            compact_tables: false,
        }
    }

    /// Construct a V2 read/write mount configuration (`file_mode = 0o644`, `dir_mode = 0o755`).
    pub fn read_write(grant_id: u32, prefix: impl Into<String>) -> Self {
        Self {
            grant_id,
            prefix: prefix.into(),
            read_only: false,
            metadata_ttl: DEFAULT_BUCKET_METADATA_TTL,
            max_staging_bytes: None,
            staging_dir: None,
            file_mode: 0o644,
            dir_mode: 0o755,
            fs_type: DEFAULT_BUCKET_FS_TYPE,
            compact_tables: false,
        }
    }

    /// Reconstruct a [`BucketFsConfig`] from a restored [`BucketMountSnapshot`].
    pub fn from_snapshot(snap: &BucketMountSnapshot) -> Self {
        let mut cfg = if snap.read_only {
            Self::read_only(snap.grant_id, snap.prefix.clone())
        } else {
            Self::read_write(snap.grant_id, snap.prefix.clone())
        };
        cfg.metadata_ttl = Duration::from_millis(snap.metadata_ttl_ms);
        cfg
    }

    pub const fn with_metadata_ttl(mut self, ttl: Duration) -> Self {
        self.metadata_ttl = ttl;
        self
    }

    pub const fn with_max_staging_bytes(mut self, max_bytes: Option<u64>) -> Self {
        self.max_staging_bytes = max_bytes;
        self
    }

    pub fn with_staging_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.staging_dir = dir;
        self
    }

    pub const fn with_compact_tables(mut self, compact: bool) -> Self {
        self.compact_tables = compact;
        self
    }
}

/// Snapshot of runtime counters for a mounted [`BucketFs`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BucketFsStats {
    pub metadata_cache_hits: u64,
    pub metadata_cache_misses: u64,
    pub range_reads: u64,
    pub staged_flushes: u64,
    pub deletes: u64,
}

/// Guest VFS [`Filesystem`] adapter backed by a [`BucketBackend`].
pub struct BucketFs {
    fs: Arc<Filesystem>,
    state: Arc<BucketFsState>,
    registry: Arc<BucketFsRegistry>,
}

/// Handle returned by [`BucketFs::mount_at`] tying a mounted [`BucketFs`] to its
/// VFS [`Mount`] handle and mountpoint path.
pub struct BucketFsHandle {
    bucket_fs: Arc<BucketFs>,
    mount: Handle<Mount>,
    mount_path: Vec<u8>,
}

impl BucketFsHandle {
    #[inline]
    pub fn bucket_fs(&self) -> &Arc<BucketFs> {
        &self.bucket_fs
    }

    #[inline]
    pub const fn mount_handle(&self) -> Handle<Mount> {
        self.mount
    }

    #[inline]
    pub fn mount_path(&self) -> &[u8] {
        &self.mount_path
    }

    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        self.bucket_fs.filesystem()
    }

    pub fn snapshot_descriptor(&self) -> BucketMountSnapshot {
        let path_str = String::from_utf8_lossy(&self.mount_path);
        self.bucket_fs.snapshot_descriptor(&path_str)
    }

    pub fn invalidate_metadata_cache(&self) {
        self.bucket_fs.invalidate_metadata_cache();
    }

    pub fn stats(&self) -> BucketFsStats {
        self.bucket_fs.stats()
    }

    pub fn take_last_error(&self) -> Option<Errno> {
        self.bucket_fs.take_last_error()
    }

    pub fn unmount(
        self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
    ) -> Result<(), Errno> {
        self.bucket_fs
            .unmount(vfs, thread, fs_ctx, &self.mount_path)
    }
}

impl BucketFs {
    /// Construct a [`BucketFs`] using [`BucketFsRegistry::global`].
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        backend: Arc<dyn BucketBackend>,
        config: BucketFsConfig,
    ) -> Result<Arc<Self>, Errno> {
        Self::new_with_registry(
            quiescence,
            thread,
            backend,
            config,
            BucketFsRegistry::global(),
        )
    }

    /// Construct a [`BucketFs`] with an explicit [`BucketFsRegistry`].
    pub fn new_with_registry(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        backend: Arc<dyn BucketBackend>,
        config: BucketFsConfig,
        registry: Arc<BucketFsRegistry>,
    ) -> Result<Arc<Self>, Errno> {
        let mount_id = NEXT_BUCKET_MOUNT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                (cur != 0 && cur < (1u32 << 24)).then_some(cur + 1)
            })
            .map_err(|_| Errno::ENOSPC)?;

        let normalized_prefix = normalize_bucket_prefix(&config.prefix);
        let state = Arc::new(BucketFsState::new(
            mount_id,
            config.clone(),
            normalized_prefix,
            backend,
        ));
        registry.register_mount(Arc::clone(&state));

        let backing: Arc<dyn FsBacking> = Arc::new(BucketFsBacking {
            state: Arc::clone(&state),
            registry: Arc::clone(&registry),
        });

        let mut fs_cfg = if config.compact_tables {
            FilesystemConfig::compact(config.fs_type)
        } else {
            FilesystemConfig {
                fs_type: config.fs_type,
                ..FilesystemConfig::default()
            }
        };
        fs_cfg.default_evictable = true;

        let fs = Filesystem::new(quiescence, thread, fs_cfg, Some(backing))
            .map_err(host_err_to_errno)?;
        fs.ensure_next_ino_at_least(1u64 << 62);

        Ok(Arc::new(Self {
            fs,
            state,
            registry,
        }))
    }

    /// Register this mount's [`BucketFsRegistry`] on `vfs` under [`BUCKET_FILE_KIND`].
    pub fn register_with_vfs(&self, vfs: &Vfs) {
        self.registry.register_with_vfs(vfs);
    }

    /// Construct a [`BucketFs`], register [`BUCKET_FILE_KIND`] on `vfs`, and mount it at
    /// `mount_path` using [`BucketFsRegistry::global`].
    pub fn mount_at(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mount_path: &[u8],
        backend: Arc<dyn BucketBackend>,
        config: BucketFsConfig,
        flags: MountFlags,
    ) -> Result<BucketFsHandle, Errno> {
        Self::mount_with_registry(
            vfs,
            thread,
            fs_ctx,
            mount_path,
            backend,
            config,
            flags,
            BucketFsRegistry::global(),
        )
    }

    /// Construct and mount a [`BucketFs`] using an explicit [`BucketFsRegistry`].
    #[allow(clippy::too_many_arguments)]
    pub fn mount_with_registry(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mount_path: &[u8],
        backend: Arc<dyn BucketBackend>,
        config: BucketFsConfig,
        flags: MountFlags,
        registry: Arc<BucketFsRegistry>,
    ) -> Result<BucketFsHandle, Errno> {
        registry.try_register_with_vfs(vfs)?;
        let effective_flags = if config.read_only {
            flags | MountFlags::RDONLY
        } else {
            flags
        };
        let bucket_fs = Self::new_with_registry(
            Arc::clone(vfs.quiescence()),
            thread,
            backend,
            config,
            registry,
        )?;
        let mount_handle = vfs.mount_at(
            thread,
            fs_ctx,
            mount_path,
            bucket_fs.filesystem(),
            effective_flags,
        )?;
        Ok(BucketFsHandle {
            bucket_fs,
            mount: mount_handle,
            mount_path: mount_path.to_vec(),
        })
    }

    /// Return the underlying [`Filesystem`] handle.
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Return the unique mount ID assigned to this [`BucketFs`].
    #[inline]
    pub fn mount_id(&self) -> u32 {
        self.state.mount_id
    }

    /// Return the [`BucketFsConfig`] used to create this mount.
    #[inline]
    pub fn config(&self) -> &BucketFsConfig {
        &self.state.config
    }

    /// Produce a portable, credential-free [`BucketMountSnapshot`] descriptor for
    /// sandbox `snapshot` / `resume` / `clone` / `move`.
    pub fn snapshot_descriptor(&self, mount_path: &str) -> BucketMountSnapshot {
        BucketMountSnapshot {
            mount_path: mount_path.to_owned(),
            grant_id: self.state.config.grant_id,
            prefix: self.state.normalized_prefix.clone(),
            read_only: self.state.config.read_only,
            metadata_ttl_ms: self.state.config.metadata_ttl.as_millis() as u64,
        }
    }

    /// Flush all cached object and directory metadata entries so subsequent lookups
    /// query the backend immediately.
    pub fn invalidate_metadata_cache(&self) {
        self.state.invalidate_metadata_cache();
    }

    /// Return runtime counters for this mount.
    pub fn stats(&self) -> BucketFsStats {
        self.state.stats()
    }

    /// Return the last recorded flush/close error, if any, without clearing it.
    pub fn last_error(&self) -> Option<Errno> {
        self.state.last_error()
    }

    /// Return and clear the last recorded flush/close error, if any.
    pub fn take_last_error(&self) -> Option<Errno> {
        self.state.take_last_error()
    }

    /// Unmount this filesystem from `vfs` at `mount_path`.
    pub fn unmount(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mount_path: &[u8],
    ) -> Result<(), Errno> {
        vfs.umount_at(thread, fs_ctx, mount_path)
    }
}
