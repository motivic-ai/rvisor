//! Guest VFS [`Filesystem`] adapter ([`VolumeFs`]) for [`SharedVolumeMount`].
//!
//! Mounts any [`SharedVolumeMount<T, U, R>`] directly inside [`rvisor_kernel_fs::Vfs`] so
//! guest POSIX syscalls (`open`, `read`, `pread`, `write`, `pwrite`, `lseek`, `fsync`,
//! `fdatasync`, `close` with close-to-open publish, `fstat`, `stat`, `readdir`, `mkdir`,
//! `rmdir`, `unlink`, `rename`, `truncate`, `ftruncate`, `chmod`, `chown`, `utimens`, and
//! `symlink`/`readlink`) execute directly against a shared volume with
//! `#![forbid(unsafe_code)]`.
//!
//! # Multi-mount dispatch
//!
//! [`Vfs::register_file_ops`] maps one [`FileOps`] implementation per [`rvisor_kernel_fs::FileKind`].
//! [`VolumeFs`] uses [`VOLUME_FILE_KIND`] (`CUSTOM_BASE + 20`, non-colliding with console `+0`,
//! nvidia `+16`, and dxg `+17`) backed by [`VolumeFsRegistry`]. Each mounted [`VolumeFs`]
//! receives a unique 24-bit `mount_id` packed into the upper bits of regular-file
//! `InodeMeta::backend_id` (`(mount_id << 40) | local_token`), so multiple independent
//! shared volumes can be mounted simultaneously inside the same [`Vfs`] (and across
//! independent sandbox [`Vfs`] instances) with O(1) dispatch and zero collisions.
//!
//! # Protocol limitations
//!
//! - Hard links are refused by `FsBacking::allows_hard_links`.
//! - **Directory `fsync(2)`:** Regular files dispatch `Vfs::fsync` (`fsync(2)` /
//!   `fdatasync(2)`) through [`FileOps::fsync`] on [`VOLUME_FILE_KIND`]. Directories use the
//!   built-in `FileKind::DIRECTORY`; callers needing an explicit flush may invoke
//!   [`VolumeFs::sync_dir`] or [`VolumeFs::sync_mount`].
//!
//! # Exit error reporting
//!
//! At sandbox teardown, [`VolumeFs::take_last_error`] (and [`VolumeFs::last_error`]) report
//! only unrecoverable losses or broken invariants — unpublished data discarded by the mount
//! (for example a directory-lease batch dropped on revocation) or a local VFS mapping
//! inconsistency (`VolumeClientError::InconsistentState`). Transient `close` publish failures
//! leave dirty pages in the mount cache (where a later guest write/close can repair them, or
//! [`VolumeFs::sync_mount`] retries and reports whatever still remains unpublished at exit),
//! and a failed idle lease release with nothing dirty is not recorded.

mod backing;
mod file_ops;
mod mount_ops;
mod state;
#[cfg(test)]
mod tests;

use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{FsContext, Mount};
use rvisor_kernel_fs::{
    DT_DIR, DT_LNK, DT_REG, FileKind as FsFileKind, Filesystem, FilesystemConfig, FsBacking,
    MountFlags, S_IFDIR, S_IFLNK, S_IFREG, Stat, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};

use crate::error::VolumeClientError;
use crate::mount::{SharedVolumeMount, VolumeCommitResult};
use crate::proto::{
    ByteRangeLock, FileKind as VolFileKind, InodeAttr, InodeId, LockKind, LockResult, OpenHandle,
    ROOT_INODE,
};
use crate::recall::RecallOutcome;
use crate::snapshot::{OpenVolumeInodeDesc, StatelessVolumeStopState, VolumeMountSnapshot};
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

use backing::VolumeFsBacking;
pub use file_ops::VolumeFsRegistry;
use mount_ops::VolumeMountOps;
use state::VolumeFsState;

/// Non-colliding custom [`rvisor_kernel_fs::FileKind`] for shared-volume regular files.
///
/// Verified non-colliding with console (`+0`), nvidia (`+16`), and dxg (`+17`).
pub const VOLUME_FILE_KIND: FsFileKind = FsFileKind(FsFileKind::CUSTOM_BASE + 20);

/// Default filesystem type label reported for mounted [`VolumeFs`] instances.
pub const DEFAULT_VOLUME_FS_TYPE: &str = "rvisor-volume";

/// Default maximum time [`VolumeFs`] waits and retries on `LeasePendingRecall` or
/// `DirLeasePendingRecall` before surfacing `Errno::EAGAIN` (`2x` the service's default
/// 5 s `recall_silence_ms`).
pub const DEFAULT_RECALL_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Initial sleep backoff when waiting for a conflicting lease recall to complete.
pub(super) const RECALL_WAIT_INITIAL_BACKOFF: Duration = Duration::from_millis(2);

/// Maximum sleep backoff when waiting for a conflicting lease recall to complete
/// (matches the warden's 25 ms recall poll cadence).
pub(super) const RECALL_WAIT_MAX_BACKOFF: Duration = Duration::from_millis(25);

/// Separate kernel-allocated VFS inode numbers from volume-assigned inode numbers.
pub(super) const LOCAL_INO_BASE: u64 = 1u64 << 62;

/// Bit shift placing the 24-bit `mount_id` into `InodeMeta::backend_id`.
const MOUNT_ID_SHIFT: u32 = 40;

/// Mask covering the 40-bit per-mount local backend token.
const LOCAL_TOKEN_MASK: u64 = (1u64 << MOUNT_ID_SHIFT) - 1;

/// Global monotonic allocator for [`VolumeFs`] mount IDs (`1..2^24`).
static NEXT_MOUNT_ID: AtomicU32 = AtomicU32::new(1);

// ---------------------------------------------------------------------------
// Error & metadata conversion helpers
// ---------------------------------------------------------------------------

/// Map a [`VolumeClientError`] to the corresponding Linux [`Errno`].
pub fn volume_err_to_errno(err: VolumeClientError) -> Errno {
    match err {
        VolumeClientError::NoSuchVolume(_) | VolumeClientError::NotFound(_) => Errno::ENOENT,
        VolumeClientError::AlreadyExists(_) => Errno::EEXIST,
        VolumeClientError::NotDir(_) => Errno::ENOTDIR,
        VolumeClientError::IsDir(_) => Errno::EISDIR,
        VolumeClientError::NotEmpty(_) => Errno::ENOTEMPTY,
        VolumeClientError::LoopDetected { .. } => Errno::EINVAL,
        VolumeClientError::SharedMmapRefused | VolumeClientError::Unsupported(_) => {
            Errno::EOPNOTSUPP
        }
        VolumeClientError::QuotaExceeded(_) => Errno::ENOSPC,
        VolumeClientError::PermissionDenied(_) => Errno::EACCES,
        VolumeClientError::InvalidArgument(_) => Errno::EINVAL,
        VolumeClientError::InvalidHandle(_) => Errno::EBADF,
        VolumeClientError::LeasePendingRecall { .. }
        | VolumeClientError::DirLeasePendingRecall { .. }
        | VolumeClientError::LockContended { .. } => Errno::EAGAIN,
        VolumeClientError::Timeout => Errno::ETIMEDOUT,
        VolumeClientError::StaleSession(_)
        | VolumeClientError::StalePlacementEpoch { .. }
        | VolumeClientError::StaleLeaseEpoch { .. }
        | VolumeClientError::ExtentVersionConflict { .. }
        | VolumeClientError::LeaseRevoked { .. }
        | VolumeClientError::LeaseRequired { .. }
        | VolumeClientError::Disconnected(_)
        | VolumeClientError::BlobIo(_)
        | VolumeClientError::ExternalPinMismatch(_)
        | VolumeClientError::UnexpectedResponse(_)
        | VolumeClientError::Wire(_)
        | VolumeClientError::Ring(_)
        | VolumeClientError::NotLeader(_)
        | VolumeClientError::InconsistentState(_) => Errno::EIO,
        VolumeClientError::Remote { code, .. } => match code {
            crate::error::wire_code::NO_SUCH_VOLUME | crate::error::wire_code::NOT_FOUND => {
                Errno::ENOENT
            }
            crate::error::wire_code::ALREADY_EXISTS => Errno::EEXIST,
            crate::error::wire_code::NOT_DIR => Errno::ENOTDIR,
            crate::error::wire_code::IS_DIR => Errno::EISDIR,
            crate::error::wire_code::NOT_EMPTY => Errno::ENOTEMPTY,
            crate::error::wire_code::QUOTA_EXCEEDED => Errno::ENOSPC,
            crate::error::wire_code::PERMISSION_DENIED => Errno::EACCES,
            crate::error::wire_code::INVALID_ARGUMENT | crate::error::wire_code::LOOP_DETECTED => {
                Errno::EINVAL
            }
            crate::error::wire_code::EXCLUSIVE_LEASE_REQUIRED => Errno::EOPNOTSUPP,
            crate::error::wire_code::LEASE_PENDING_RECALL
            | crate::error::wire_code::DIR_LEASE_PENDING_RECALL => Errno::EAGAIN,
            _ => Errno::EIO,
        },
    }
}

pub(super) fn is_pending_recall(err: &VolumeClientError) -> bool {
    matches!(
        err,
        VolumeClientError::LeasePendingRecall { .. }
            | VolumeClientError::DirLeasePendingRecall { .. }
            | VolumeClientError::Remote {
                code: crate::error::wire_code::LEASE_PENDING_RECALL
                    | crate::error::wire_code::DIR_LEASE_PENDING_RECALL,
                ..
            }
    )
}

fn host_err_to_errno(err: HostError) -> Errno {
    match err {
        HostError::OutOfMemory => Errno::ENOMEM,
        _ => Errno::EIO,
    }
}

fn vol_kind_to_mode_type(kind: VolFileKind) -> u32 {
    match kind {
        VolFileKind::Regular => S_IFREG,
        VolFileKind::Directory => S_IFDIR,
        VolFileKind::Symlink => S_IFLNK,
    }
}

pub(super) fn vol_kind_to_fs_file_kind(kind: VolFileKind) -> FsFileKind {
    match kind {
        VolFileKind::Regular => VOLUME_FILE_KIND,
        VolFileKind::Directory => FsFileKind::DIRECTORY,
        VolFileKind::Symlink => FsFileKind::SYMLINK,
    }
}

pub(super) fn vol_kind_to_dtype(kind: VolFileKind) -> u8 {
    match kind {
        VolFileKind::Regular => DT_REG,
        VolFileKind::Directory => DT_DIR,
        VolFileKind::Symlink => DT_LNK,
    }
}

pub(super) fn full_posix_mode(kind: VolFileKind, perms: u32) -> u32 {
    vol_kind_to_mode_type(kind) | (perms & 0o7777)
}

pub(super) fn ms_to_ns(unix_ms: u64) -> u64 {
    unix_ms.saturating_mul(1_000_000)
}

pub(super) fn attr_to_stat(dev: u64, attr: &InodeAttr) -> Stat {
    let atime_ns = ms_to_ns(attr.atime_unix_ms);
    let mtime_ns = ms_to_ns(attr.mtime_unix_ms);
    Stat {
        dev,
        ino: attr.inode,
        mode: full_posix_mode(attr.kind, attr.mode),
        nlink: attr.nlink,
        uid: attr.uid,
        gid: attr.gid,
        rdev: 0,
        size: attr.size,
        blksize: 4096,
        blocks: attr.size.div_ceil(512),
        atime_ns,
        mtime_ns,
        ctime_ns: mtime_ns,
    }
}

pub(super) fn pack_backend_id(mount_id: u32, local_token: u64) -> u64 {
    ((u64::from(mount_id)) << MOUNT_ID_SHIFT) | (local_token & LOCAL_TOKEN_MASK)
}

pub(super) fn unpack_mount_id(backend_id: u64) -> u32 {
    (backend_id >> MOUNT_ID_SHIFT) as u32
}

// ---------------------------------------------------------------------------

/// Configuration for constructing a [`VolumeFs`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeFsConfig {
    /// Filesystem type name reported by [`Filesystem::fs_type`].
    pub fs_type: &'static str,
    /// When `true` (default), cached dentries revalidate against the volume on lookup so
    /// cross-sandbox creates, unlinks, renames, and size/mtime updates are observed
    /// immediately.
    pub revalidate_dentries: bool,
    /// When `true`, uses compact [`FilesystemConfig::compact`] table sizes.
    pub compact_tables: bool,
    /// Maximum time to wait and retry when the volume service reports
    /// `LeasePendingRecall` or `DirLeasePendingRecall` before returning `Errno::EAGAIN`.
    ///
    /// Set to [`Duration::ZERO`] to fail immediately with `Errno::EAGAIN` on recall
    /// contention.
    pub recall_wait_timeout: Duration,
    /// When `true`, all mutating VFS operations return `Errno::EROFS`. Automatically
    /// enforced when the underlying [`SharedVolumeMount`] is read-only or snapshot-pinned.
    pub read_only: bool,
}

impl Default for VolumeFsConfig {
    fn default() -> Self {
        Self {
            fs_type: DEFAULT_VOLUME_FS_TYPE,
            revalidate_dentries: true,
            compact_tables: false,
            recall_wait_timeout: DEFAULT_RECALL_WAIT_TIMEOUT,
            read_only: false,
        }
    }
}

impl VolumeFsConfig {
    pub fn compact() -> Self {
        Self {
            compact_tables: true,
            ..Self::default()
        }
    }

    pub const fn with_revalidate_dentries(mut self, revalidate: bool) -> Self {
        self.revalidate_dentries = revalidate;
        self
    }

    pub const fn with_fs_type(mut self, fs_type: &'static str) -> Self {
        self.fs_type = fs_type;
        self
    }

    pub const fn with_recall_wait_timeout(mut self, timeout: Duration) -> Self {
        self.recall_wait_timeout = timeout;
        self
    }

    pub const fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

/// Guest VFS [`Filesystem`] adapter backed by a [`SharedVolumeMount`].
pub struct VolumeFs {
    fs: Arc<Filesystem>,
    state: Arc<VolumeFsState>,
    registry: Arc<VolumeFsRegistry>,
}

/// Handle returned by [`VolumeFs::mount_at`] tying a mounted [`VolumeFs`] to its
/// VFS [`Mount`] handle and mountpoint path.
pub struct VolumeFsHandle {
    volume_fs: Arc<VolumeFs>,
    mount: Handle<Mount>,
    mount_path: Vec<u8>,
}

impl VolumeFsHandle {
    /// Return the underlying [`VolumeFs`] adapter.
    #[inline]
    pub fn volume_fs(&self) -> &Arc<VolumeFs> {
        &self.volume_fs
    }

    /// Return the VFS [`Handle<Mount>`] for this mountpoint.
    #[inline]
    pub const fn mount_handle(&self) -> Handle<Mount> {
        self.mount
    }

    /// Return the guest path where this volume was mounted.
    #[inline]
    pub fn mount_path(&self) -> &[u8] {
        &self.mount_path
    }

    /// Return the underlying [`Filesystem`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        self.volume_fs.filesystem()
    }

    /// Flush the volume root directory lease (if any) and publish any pending dirty data
    /// for `inode`.
    pub fn sync_file(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        self.volume_fs.sync_file(inode)
    }

    /// Resolve a guest VFS inode number (`Stat::ino`) to its backing volume [`InodeId`].
    pub fn resolve_vol_ino(&self, vfs_ino: u64) -> Option<InodeId> {
        self.volume_fs.resolve_vol_ino(vfs_ino)
    }

    /// Flush any pending directory batch under `dir_inode` (defaulting to `ROOT_INODE` if
    /// called via [`Self::sync_root`]).
    pub fn sync_dir(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError> {
        self.volume_fs.sync_dir(dir_inode)
    }

    /// Flush pending directory mutations on the volume root directory.
    pub fn sync_root(&self) -> Result<u32, VolumeClientError> {
        self.volume_fs.sync_dir(ROOT_INODE)
    }

    /// Release every directory lease whose batch is empty and every idle file lease.
    pub fn release_idle_leases(&self) -> Result<(), VolumeClientError> {
        self.volume_fs.release_idle_leases()
    }

    /// Flush every directory lease, publish every dirty inode, and release every idle lease.
    pub fn flush_all_and_release_idle(&self) -> Result<(), VolumeClientError> {
        self.volume_fs.flush_all_and_release_idle()
    }

    /// Returns `true` if this mount is read-only (including pinned snapshot mounts).
    pub fn is_read_only(&self) -> bool {
        self.volume_fs.is_read_only()
    }

    /// Flush all dirty state, release active leases, and commit a volume snapshot (`#1380`).
    pub fn commit(&self) -> Result<VolumeCommitResult, VolumeClientError> {
        self.volume_fs.commit()
    }

    /// Refresh local clean metadata caches (`#1380` Modal-compatible `reload()`).
    pub fn reload(&self) -> Result<(), VolumeClientError> {
        self.volume_fs.reload()
    }

    /// Drain and handle any pending file or directory lease recalls.
    pub fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        self.volume_fs.poll_and_handle_recalls(poll_service)
    }

    /// Long-poll for pending file or directory lease recalls up to `timeout` and handle them
    /// (`#1465`).
    pub fn wait_and_handle_recalls(
        &self,
        timeout: Duration,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        self.volume_fs.wait_and_handle_recalls(timeout)
    }

    /// Wake any thread parked in [`Self::wait_and_handle_recalls`].
    pub fn wake_recall_waiter(&self) {
        self.volume_fs.wake_recall_waiter()
    }

    /// Acquire an advisory byte-range lock on `ino` (`#1465` cross-mount lock hook).
    pub fn lock_inode(
        &self,
        ino: u64,
        owner: u64,
        kind: LockKind,
        start: u64,
        len: u64,
        blocking: bool,
    ) -> Result<(), Errno> {
        self.volume_fs
            .lock_inode(ino, owner, kind, start, len, blocking)
    }

    /// Release an advisory byte-range lock on `ino` (flushing dirty data first when non-exclusive).
    pub fn unlock_inode(&self, ino: u64, owner: u64, start: u64, len: u64) -> Result<(), Errno> {
        self.volume_fs.unlock_inode(ino, owner, start, len)
    }

    /// Query whether `(owner, kind, start, len)` conflicts with another owner's lock on `ino`.
    pub fn query_lock(
        &self,
        ino: u64,
        owner: u64,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<Option<ByteRangeLock>, Errno> {
        self.volume_fs.query_lock(ino, owner, kind, start, len)
    }

    /// Release all advisory locks held by `owner` on `ino` (for `close(2)` POSIX cleanup).
    pub fn release_owner_locks(&self, ino: u64, owner: u64) -> Result<(), Errno> {
        self.volume_fs.release_owner_locks(ino, owner)
    }

    /// Prepare this mount for a stateless sandbox stop (`#1710` Slice 2), stamping
    /// `self.mount_path` into the returned [`StatelessVolumeStopState`].
    pub fn prepare_stateless_stop(
        &self,
        open_offsets: &[(u64, u64, u32)],
    ) -> Result<StatelessVolumeStopState, VolumeClientError> {
        let mut state = self.volume_fs.prepare_stateless_stop(open_offsets)?;
        state.mount_path = self.mount_path.clone();
        Ok(state)
    }

    /// Re-open open-inode descriptors from a [`StatelessVolumeStopState`] fresh against the
    /// live or snapshot volume (`#1710` Slice 2).
    pub fn reopen_stateless_inodes(
        &self,
        state: &StatelessVolumeStopState,
    ) -> Result<Vec<Result<OpenHandle, VolumeClientError>>, VolumeClientError> {
        self.volume_fs.reopen_stateless_inodes(state)
    }

    /// Capture a clone/resume [`VolumeMountSnapshot`] from the underlying mount.
    pub fn export_mount_state(&self) -> VolumeMountSnapshot {
        self.volume_fs.export_mount_state()
    }

    /// Return and clear any recorded data-loss or invariant-violation error for this mount.
    ///
    /// Returns `Some` only when unpublished bytes or batched operations were discarded by the
    /// mount or a local VFS invariant was broken; transient `close` publish failures remain in
    /// the cache for [`VolumeFs::sync_mount`] to retry and report.
    pub fn take_last_error(&self) -> Option<VolumeClientError> {
        self.volume_fs.take_last_error()
    }

    /// Unmount this volume from `vfs` at its original mountpoint path.
    pub fn unmount(
        self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
    ) -> Result<(), Errno> {
        self.volume_fs
            .unmount(vfs, thread, fs_ctx, &self.mount_path)
    }
}

impl VolumeFs {
    /// Construct a [`VolumeFs`] using the process-wide [`VolumeFsRegistry::global`] and
    /// default [`VolumeFsConfig`].
    pub fn new<T, U, R>(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        mount: SharedVolumeMount<T, U, R>,
    ) -> Result<Arc<Self>, Errno>
    where
        T: VolumeTransport + 'static,
        U: BlobUploader + 'static,
        R: BlobReader + 'static,
    {
        Self::new_with_options(
            quiescence,
            thread,
            Arc::new(mount),
            VolumeFsConfig::default(),
            VolumeFsRegistry::global(),
        )
    }

    /// Construct a [`VolumeFs`] from an `Arc<SharedVolumeMount<T, U, R>>`, explicit
    /// [`VolumeFsConfig`], and [`VolumeFsRegistry`].
    pub fn new_with_options<T, U, R>(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        mount: Arc<SharedVolumeMount<T, U, R>>,
        config: VolumeFsConfig,
        registry: Arc<VolumeFsRegistry>,
    ) -> Result<Arc<Self>, Errno>
    where
        T: VolumeTransport + 'static,
        U: BlobUploader + 'static,
        R: BlobReader + 'static,
    {
        let mount_id = NEXT_MOUNT_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                (cur != 0 && cur < (1u32 << 24)).then_some(cur + 1)
            })
            .map_err(|_| Errno::ENOSPC)?;

        let state = Arc::new(VolumeFsState::new(
            mount_id,
            config.clone(),
            mount as Arc<dyn VolumeMountOps>,
        ));
        registry.register_mount(Arc::clone(&state));

        let backing: Arc<dyn FsBacking> = Arc::new(VolumeFsBacking {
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
        fs.ensure_next_ino_at_least(LOCAL_INO_BASE);

        Ok(Arc::new(Self {
            fs,
            state,
            registry,
        }))
    }

    /// Register this mount's [`VolumeFsRegistry`] on `vfs` under [`VOLUME_FILE_KIND`].
    pub fn register_with_vfs(&self, vfs: &Vfs) {
        self.registry.register_with_vfs(vfs);
    }

    /// Construct a [`VolumeFs`], register [`VOLUME_FILE_KIND`] on `vfs`, and mount it at
    /// `mount_path`.
    pub fn mount_at<T, U, R>(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mount_path: &[u8],
        mount: SharedVolumeMount<T, U, R>,
        flags: MountFlags,
    ) -> Result<VolumeFsHandle, Errno>
    where
        T: VolumeTransport + 'static,
        U: BlobUploader + 'static,
        R: BlobReader + 'static,
    {
        Self::mount_shared_at(
            vfs,
            thread,
            fs_ctx,
            mount_path,
            Arc::new(mount),
            flags,
            VolumeFsConfig::default(),
            VolumeFsRegistry::global(),
        )
    }

    /// Construct and mount an `Arc<SharedVolumeMount<T, U, R>>` with explicit
    /// [`VolumeFsConfig`] and [`VolumeFsRegistry`] (allowing the caller to retain a typed
    /// `Arc<SharedVolumeMount<T, U, R>>` handle alongside the mounted [`VolumeFsHandle`]).
    #[allow(clippy::too_many_arguments)]
    pub fn mount_shared_at<T, U, R>(
        vfs: &Arc<Vfs>,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
        mount_path: &[u8],
        mount: Arc<SharedVolumeMount<T, U, R>>,
        flags: MountFlags,
        config: VolumeFsConfig,
        registry: Arc<VolumeFsRegistry>,
    ) -> Result<VolumeFsHandle, Errno>
    where
        T: VolumeTransport + 'static,
        U: BlobUploader + 'static,
        R: BlobReader + 'static,
    {
        registry.try_register_with_vfs(vfs)?;
        let volume_fs = Self::new_with_options(
            Arc::clone(vfs.quiescence()),
            thread,
            mount,
            config,
            registry,
        )?;
        let mount_handle =
            vfs.mount_at(thread, fs_ctx, mount_path, volume_fs.filesystem(), flags)?;
        Ok(VolumeFsHandle {
            volume_fs,
            mount: mount_handle,
            mount_path: mount_path.to_vec(),
        })
    }

    /// Return the underlying [`Filesystem`] handle.
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Return the unique mount ID assigned to this [`VolumeFs`].
    #[inline]
    pub fn mount_id(&self) -> u32 {
        self.state.mount_id
    }

    /// Return the [`VolumeFsConfig`] used to create this mount.
    #[inline]
    pub fn config(&self) -> &VolumeFsConfig {
        &self.state.config
    }

    /// Return the configured recall-wait timeout for this mount.
    #[inline]
    pub fn recall_wait_timeout(&self) -> Duration {
        self.state.config.recall_wait_timeout
    }

    /// Synchronize a specific volume inode (`fsync_file`).
    pub fn sync_file(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        self.state.mount.fsync_file(inode)
    }

    /// Resolve a guest VFS inode number (`Stat::ino`) to its backing volume [`InodeId`].
    pub fn resolve_vol_ino(&self, vfs_ino: u64) -> Option<InodeId> {
        self.state.resolve_vol_ino(vfs_ino)
    }

    /// Flush any pending directory-lease batch on `dir_inode` (`fsync_dir`).
    pub fn sync_dir(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError> {
        self.state.mount.fsync_dir(dir_inode)
    }

    /// Publish everything this mount still holds unpublished: every pending directory-lease
    /// batch and every inode that still has dirty data.
    ///
    /// Attempts all pending batches and dirty inodes and returns the first error if anything
    /// still remains unpublished (or was discarded during this sync).
    pub fn sync_mount(&self) -> Result<u32, VolumeClientError> {
        self.state.mount.sync_mount()
    }

    /// Release every directory lease whose batch is empty and every idle file lease.
    pub fn release_idle_leases(&self) -> Result<(), VolumeClientError> {
        self.state.mount.release_idle_leases()
    }

    /// Flush every directory lease, publish every dirty inode, and release every idle lease.
    pub fn flush_all_and_release_idle(&self) -> Result<(), VolumeClientError> {
        self.state.mount.flush_all_and_release_idle()
    }

    /// Returns `true` if this mount is read-only (including pinned snapshot mounts).
    pub fn is_read_only(&self) -> bool {
        self.state.is_read_only()
    }

    /// Flush all dirty state, release active leases, and commit a volume snapshot (`#1380`).
    pub fn commit(&self) -> Result<VolumeCommitResult, VolumeClientError> {
        if self.state.is_read_only() {
            return Err(VolumeClientError::PermissionDenied(
                "read-only volume mount".into(),
            ));
        }
        self.state.mount.commit()
    }

    /// Refresh local clean metadata caches (`#1380` Modal-compatible `reload()`).
    pub fn reload(&self) -> Result<(), VolumeClientError> {
        self.state.mount.reload()
    }

    /// Drain pushed recall notices (and optionally poll the volume service) and handle them.
    pub fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        self.state.mount.poll_and_handle_recalls(poll_service)
    }

    /// Long-poll for pending file or directory lease recalls up to `timeout` and handle them
    /// (`#1465`).
    pub fn wait_and_handle_recalls(
        &self,
        timeout: Duration,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        self.state.mount.wait_and_handle_recalls(timeout)
    }

    /// Wake any thread parked in [`Self::wait_and_handle_recalls`].
    pub fn wake_recall_waiter(&self) {
        self.state.mount.wake_recall_waiter()
    }

    /// Acquire an advisory byte-range lock on `ino` (`#1465` cross-mount lock hook).
    ///
    /// When `blocking == false`, returns `Err(Errno::EAGAIN)` immediately on lock contention.
    /// When `blocking == true`, retries with bounded backoff up to `recall_wait_timeout`.
    pub fn lock_inode(
        &self,
        ino: u64,
        owner: u64,
        kind: LockKind,
        start: u64,
        len: u64,
        blocking: bool,
    ) -> Result<(), Errno> {
        let vol_ino = self.resolve_vol_ino(ino).unwrap_or(ino);
        let timeout = self.state.config.recall_wait_timeout;
        let deadline = Instant::now().checked_add(timeout);
        let mut backoff = RECALL_WAIT_INITIAL_BACKOFF;
        loop {
            match self.state.mount.lock(vol_ino, owner, kind, start, len) {
                Ok(LockResult::Acquired) => return Ok(()),
                Ok(LockResult::Contended) => {
                    if !blocking || timeout.is_zero() {
                        return Err(Errno::EAGAIN);
                    }
                    let sleep_for = match deadline {
                        Some(dl) => {
                            let now = Instant::now();
                            if now >= dl {
                                return Err(Errno::EAGAIN);
                            }
                            backoff.min(dl.saturating_duration_since(now))
                        }
                        None => backoff,
                    };
                    std::thread::sleep(sleep_for);
                    backoff = backoff.saturating_mul(2).min(RECALL_WAIT_MAX_BACKOFF);
                }
                Err(err) if is_pending_recall(&err) && !timeout.is_zero() => {
                    let sleep_for = match deadline {
                        Some(dl) => {
                            let now = Instant::now();
                            if now >= dl {
                                return Err(self.state.map_err(err));
                            }
                            backoff.min(dl.saturating_duration_since(now))
                        }
                        None => backoff,
                    };
                    std::thread::sleep(sleep_for);
                    backoff = backoff.saturating_mul(2).min(RECALL_WAIT_MAX_BACKOFF);
                }
                Err(err) => return Err(self.state.map_err(err)),
            }
        }
    }

    /// Release an advisory byte-range lock on `ino` (flushing dirty data first when non-exclusive).
    pub fn unlock_inode(&self, ino: u64, owner: u64, start: u64, len: u64) -> Result<(), Errno> {
        let vol_ino = self.resolve_vol_ino(ino).unwrap_or(ino);
        self.state
            .retry_on_pending_recall(|| self.state.mount.unlock(vol_ino, owner, start, len))
            .map_err(|e| self.state.map_err(e))
    }

    /// Query whether `(owner, kind, start, len)` conflicts with another owner's lock on `ino`.
    pub fn query_lock(
        &self,
        ino: u64,
        owner: u64,
        kind: LockKind,
        start: u64,
        len: u64,
    ) -> Result<Option<ByteRangeLock>, Errno> {
        let vol_ino = self.resolve_vol_ino(ino).unwrap_or(ino);
        self.state
            .retry_on_pending_recall(|| {
                self.state
                    .mount
                    .query_lock(vol_ino, owner, kind, start, len)
            })
            .map_err(|e| self.state.map_err(e))
    }

    /// Release all advisory locks held by `owner` on `ino` (for `close(2)` POSIX cleanup).
    pub fn release_owner_locks(&self, ino: u64, owner: u64) -> Result<(), Errno> {
        let vol_ino = self.resolve_vol_ino(ino).unwrap_or(ino);
        self.state
            .retry_on_pending_recall(|| self.state.mount.release_owner_locks(vol_ino, owner))
            .map_err(|e| self.state.map_err(e))
    }

    /// Prepare this mount for a stateless sandbox stop (`#1710` Slice 2).
    ///
    /// Flushes all dirty data, releases all held file/dir leases, and returns a
    /// [`StatelessVolumeStopState`]. When `open_offsets` is non-empty, each `(vfs_ino, offset,
    /// flags)` entry is mapped to its backing volume inode; when empty, falls back to the open
    /// handles recorded on the underlying mount.
    pub fn prepare_stateless_stop(
        &self,
        open_offsets: &[(u64, u64, u32)],
    ) -> Result<StatelessVolumeStopState, VolumeClientError> {
        let mount_descs = self.state.mount.prepare_stateless_stop()?;
        let open_inodes = if open_offsets.is_empty() {
            mount_descs
        } else {
            open_offsets
                .iter()
                .map(|&(vfs_ino, offset, flags)| OpenVolumeInodeDesc {
                    inode: self.resolve_vol_ino(vfs_ino).unwrap_or(vfs_ino),
                    offset,
                    flags,
                })
                .collect()
        };
        Ok(StatelessVolumeStopState {
            volume_id: self.state.mount.volume_id(),
            mount_path: Vec::new(),
            read_only: self.state.is_read_only(),
            snapshot_root: self.state.mount.snapshot_root(),
            open_inodes,
        })
    }

    /// Re-open open-inode descriptors from a [`StatelessVolumeStopState`] fresh against the
    /// live or snapshot volume (`#1710` Slice 2).
    pub fn reopen_stateless_inodes(
        &self,
        state: &StatelessVolumeStopState,
    ) -> Result<Vec<Result<OpenHandle, VolumeClientError>>, VolumeClientError> {
        self.state.mount.reopen_stateless_inodes(&state.open_inodes)
    }

    /// Capture a [`VolumeMountSnapshot`] of the underlying [`SharedVolumeMount`].
    pub fn export_mount_state(&self) -> VolumeMountSnapshot {
        self.state.mount.export_mount_state()
    }

    /// Return any recorded data-loss or invariant-violation error for this mount, if any.
    ///
    /// An error here means unpublished bytes or batched operations were discarded by the mount
    /// or a local VFS invariant was broken (`VolumeClientError::InconsistentState`). Transient
    /// `close` publish failures leave dirty data in the cache for [`Self::sync_mount`] to retry
    /// and report, and failed idle lease releases with nothing dirty are not recorded.
    pub fn last_error(&self) -> Option<VolumeClientError> {
        let state_err = self
            .state
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let discarded_err = self.state.mount.discarded_data_error();
        combine_exit_errors(state_err, discarded_err)
    }

    /// Return and clear any recorded data-loss or invariant-violation error for this mount.
    ///
    /// An error here means unpublished bytes or batched operations were discarded by the mount
    /// or a local VFS invariant was broken (`VolumeClientError::InconsistentState`). Transient
    /// `close` publish failures leave dirty data in the cache for [`Self::sync_mount`] to retry
    /// and report, and failed idle lease releases with nothing dirty are not recorded.
    pub fn take_last_error(&self) -> Option<VolumeClientError> {
        let state_err = self
            .state
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let discarded_err = self.state.mount.take_discarded_data_error();
        combine_exit_errors(state_err, discarded_err)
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

    /// Backing inode-table entry counts for integration-test leak checks:
    /// `(entry_meta, vfs_to_vol, vol_to_vfs, live_vol_inodes, backend_to_vol, vol_to_backend)`.
    ///
    /// Note that `vfs_to_vol` and `vol_to_vfs` permanently hold `ROOT_INODE`.
    #[doc(hidden)]
    pub fn debug_table_counts(&self) -> (usize, usize, usize, usize, usize, usize) {
        let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
        (
            guard.entry_meta.len(),
            guard.vfs_to_vol.len(),
            guard.vol_to_vfs.len(),
            guard.live_vol_inodes.len(),
            guard.backend_to_vol.len(),
            guard.vol_to_backend.len(),
        )
    }

    /// Returns whether any backing table holds an entry for `ino`.
    #[doc(hidden)]
    pub fn debug_has_inode_bookkeeping(&self, ino: u64) -> bool {
        let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
        guard.entry_meta.contains_key(&ino)
            || guard.vfs_to_vol.contains_key(&ino)
            || guard.vol_to_vfs.contains_key(&ino)
            || guard.vol_to_vfs.values().any(|v| v.contains(&ino))
            || guard.live_vol_inodes.contains_key(&ino)
            || guard.vol_to_backend.contains_key(&ino)
            || guard.backend_to_vol.values().any(|&v| v == ino)
            || guard.pending_lookups.contains_key(&ino)
    }

    /// Number of staged entries currently held in `pending_lookups`.
    #[doc(hidden)]
    pub fn debug_pending_lookup_count(&self) -> usize {
        self.state
            .table
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pending_lookups
            .len()
    }
}

fn combine_exit_errors(
    state_err: Option<VolumeClientError>,
    discarded_err: Option<VolumeClientError>,
) -> Option<VolumeClientError> {
    match (state_err, discarded_err) {
        (Some(a), Some(b)) => Some(VolumeClientError::InconsistentState(format!("{a}; {b}"))),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}
