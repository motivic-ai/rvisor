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

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Dentry, FileContent, FsContext, Inode, Mount};
use rvisor_kernel_fs::abi::{is_dir, is_reg, is_symlink};
use rvisor_kernel_fs::{
    BackingAttrs, BackingEntry, BackingMetaExtra, BackingSetattr, CreateInodeSpec, DT_DIR, DT_LNK,
    DT_REG, Dirent, FileKind as FsFileKind, FileOpContext, FileOps, Filesystem, FilesystemConfig,
    FsBacking, InodeMeta, MountFlags, OpenFlags as FsOpenFlags, PollEvents, RENAME_EXCHANGE,
    RENAME_NOREPLACE, Revalidated, S_IFDIR, S_IFLNK, S_IFREG, SeekFrom, Stat, UtimeSpec, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};

use crate::error::VolumeClientError;
use crate::mount::SharedVolumeMount;
use crate::proto::{
    DirEntry, FileKind as VolFileKind, InodeAttr, InodeId, OpenFlags as VolOpenFlags, OpenHandle,
    ROOT_INODE,
};
use crate::recall::RecallOutcome;
use crate::snapshot::VolumeMountSnapshot;
use crate::transport::{BlobReader, BlobUploader, VolumeTransport};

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
const RECALL_WAIT_INITIAL_BACKOFF: Duration = Duration::from_millis(2);

/// Maximum sleep backoff when waiting for a conflicting lease recall to complete
/// (matches the warden's 25 ms recall poll cadence).
const RECALL_WAIT_MAX_BACKOFF: Duration = Duration::from_millis(25);

/// Separate kernel-allocated VFS inode numbers from volume-assigned inode numbers.
const LOCAL_INO_BASE: u64 = 1u64 << 62;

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

fn is_pending_recall(err: &VolumeClientError) -> bool {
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

fn vol_kind_to_fs_file_kind(kind: VolFileKind) -> FsFileKind {
    match kind {
        VolFileKind::Regular => VOLUME_FILE_KIND,
        VolFileKind::Directory => FsFileKind::DIRECTORY,
        VolFileKind::Symlink => FsFileKind::SYMLINK,
    }
}

fn vol_kind_to_dtype(kind: VolFileKind) -> u8 {
    match kind {
        VolFileKind::Regular => DT_REG,
        VolFileKind::Directory => DT_DIR,
        VolFileKind::Symlink => DT_LNK,
    }
}

fn full_posix_mode(kind: VolFileKind, perms: u32) -> u32 {
    vol_kind_to_mode_type(kind) | (perms & 0o7777)
}

fn ms_to_ns(unix_ms: u64) -> u64 {
    unix_ms.saturating_mul(1_000_000)
}

fn attr_to_stat(dev: u64, attr: &InodeAttr) -> Stat {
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

fn pack_backend_id(mount_id: u32, local_token: u64) -> u64 {
    ((u64::from(mount_id)) << MOUNT_ID_SHIFT) | (local_token & LOCAL_TOKEN_MASK)
}

fn unpack_mount_id(backend_id: u64) -> u32 {
    (backend_id >> MOUNT_ID_SHIFT) as u32
}

// ---------------------------------------------------------------------------
// Type-erased SharedVolumeMount operations trait
// ---------------------------------------------------------------------------

trait VolumeMountOps: Send + Sync {
    fn lookup(&self, parent: InodeId, name: &str) -> Result<InodeAttr, VolumeClientError>;
    fn readdir(&self, dir: InodeId) -> Result<Vec<DirEntry>, VolumeClientError>;
    fn getattr(&self, inode: InodeId) -> Result<InodeAttr, VolumeClientError>;
    fn cached_attr(&self, inode: InodeId) -> Option<InodeAttr>;
    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        inode: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        mtime_unix_ms: Option<u64>,
        atime_unix_ms: Option<u64>,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn create(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn symlink(
        &self,
        parent: InodeId,
        name: &str,
        target: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn mkdir(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn unlink(&self, parent: InodeId, name: &str, is_dir: bool) -> Result<(), VolumeClientError>;
    fn mark_inode_unlinked(&self, inode: InodeId);
    fn rename(
        &self,
        old_parent: InodeId,
        old_name: &str,
        new_parent: InodeId,
        new_name: &str,
    ) -> Result<InodeAttr, VolumeClientError>;
    fn open(&self, inode: InodeId, flags: VolOpenFlags) -> Result<OpenHandle, VolumeClientError>;
    fn read(
        &self,
        handle: OpenHandle,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, VolumeClientError>;
    fn write(
        &self,
        handle: OpenHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeClientError>;
    fn write_append(
        &self,
        handle: OpenHandle,
        vol_ino: InodeId,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError>;
    fn close(&self, handle: OpenHandle) -> Result<(), VolumeClientError>;
    fn fsync_file(&self, inode: InodeId) -> Result<(), VolumeClientError>;
    fn fsync_dir(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError>;
    fn release_idle_leases(&self) -> Result<(), VolumeClientError>;
    fn flush_all_and_release_idle(&self) -> Result<(), VolumeClientError>;
    fn sync_mount(&self) -> Result<u32, VolumeClientError>;
    fn discarded_data_error(&self) -> Option<VolumeClientError>;
    fn take_discarded_data_error(&self) -> Option<VolumeClientError>;
    fn publish_dirty(&self, inode: InodeId) -> Result<u64, VolumeClientError>;
    fn needs_publish(&self, inode: InodeId) -> bool;
    fn is_unpublished_dir_file(&self, inode: InodeId) -> bool;
    fn effective_attr(&self, attr: InodeAttr) -> InodeAttr;
    fn truncate(&self, inode: InodeId, new_size: u64) -> Result<InodeAttr, VolumeClientError>;
    fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError>;
    fn export_mount_state(&self) -> VolumeMountSnapshot;
}

impl<T, U, R> VolumeMountOps for SharedVolumeMount<T, U, R>
where
    T: VolumeTransport + 'static,
    U: BlobUploader + 'static,
    R: BlobReader + 'static,
{
    fn lookup(&self, parent: InodeId, name: &str) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::lookup(self, parent, name)
    }

    fn readdir(&self, dir: InodeId) -> Result<Vec<DirEntry>, VolumeClientError> {
        SharedVolumeMount::readdir(self, dir)
    }

    fn getattr(&self, inode: InodeId) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::getattr(self, inode)
    }

    fn cached_attr(&self, inode: InodeId) -> Option<InodeAttr> {
        SharedVolumeMount::cached_attr(self, inode)
    }

    fn setattr(
        &self,
        inode: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        mtime_unix_ms: Option<u64>,
        atime_unix_ms: Option<u64>,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::setattr(
            self,
            inode,
            mode,
            uid,
            gid,
            size,
            mtime_unix_ms,
            atime_unix_ms,
        )
    }

    fn create(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::create(self, parent, name, mode, uid, gid)
    }

    fn symlink(
        &self,
        parent: InodeId,
        name: &str,
        target: &[u8],
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::symlink(self, parent, name, target, mode, uid, gid)
    }
    fn mkdir(
        &self,
        parent: InodeId,
        name: &str,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::mkdir(self, parent, name, mode, uid, gid)
    }

    fn unlink(&self, parent: InodeId, name: &str, is_dir: bool) -> Result<(), VolumeClientError> {
        SharedVolumeMount::unlink(self, parent, name, is_dir)
    }

    fn mark_inode_unlinked(&self, inode: InodeId) {
        SharedVolumeMount::mark_inode_unlinked(self, inode)
    }

    fn rename(
        &self,
        old_parent: InodeId,
        old_name: &str,
        new_parent: InodeId,
        new_name: &str,
    ) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::rename(self, old_parent, old_name, new_parent, new_name)
    }

    fn open(&self, inode: InodeId, flags: VolOpenFlags) -> Result<OpenHandle, VolumeClientError> {
        SharedVolumeMount::open(self, inode, flags)
    }

    fn read(
        &self,
        handle: OpenHandle,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, VolumeClientError> {
        SharedVolumeMount::read(self, handle, offset, len)
    }

    fn write(
        &self,
        handle: OpenHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, VolumeClientError> {
        SharedVolumeMount::write(self, handle, offset, data)
    }

    fn write_append(
        &self,
        handle: OpenHandle,
        _vol_ino: InodeId,
        data: &[u8],
    ) -> Result<(usize, u64), VolumeClientError> {
        SharedVolumeMount::write_append(self, handle, data)
    }

    fn close(&self, handle: OpenHandle) -> Result<(), VolumeClientError> {
        SharedVolumeMount::close(self, handle)
    }

    fn fsync_file(&self, inode: InodeId) -> Result<(), VolumeClientError> {
        SharedVolumeMount::fsync_file(self, inode)
    }

    fn fsync_dir(&self, dir_inode: InodeId) -> Result<u32, VolumeClientError> {
        SharedVolumeMount::fsync_dir(self, dir_inode)
    }

    fn release_idle_leases(&self) -> Result<(), VolumeClientError> {
        SharedVolumeMount::release_idle_leases(self)
    }

    fn flush_all_and_release_idle(&self) -> Result<(), VolumeClientError> {
        SharedVolumeMount::flush_all_and_release_idle(self)
    }

    fn sync_mount(&self) -> Result<u32, VolumeClientError> {
        SharedVolumeMount::sync_mount(self)
    }

    fn discarded_data_error(&self) -> Option<VolumeClientError> {
        SharedVolumeMount::discarded_data_error(self)
    }

    fn take_discarded_data_error(&self) -> Option<VolumeClientError> {
        SharedVolumeMount::take_discarded_data_error(self)
    }

    fn publish_dirty(&self, inode: InodeId) -> Result<u64, VolumeClientError> {
        SharedVolumeMount::publish_dirty(self, inode)
    }

    fn needs_publish(&self, inode: InodeId) -> bool {
        SharedVolumeMount::needs_publish(self, inode)
    }

    fn is_unpublished_dir_file(&self, inode: InodeId) -> bool {
        SharedVolumeMount::is_unpublished_dir_file(self, inode)
    }

    fn effective_attr(&self, attr: InodeAttr) -> InodeAttr {
        if self.file_lease(attr.inode).is_some() || self.has_unpublished_state(attr.inode) {
            SharedVolumeMount::getattr(self, attr.inode).unwrap_or(attr)
        } else {
            attr
        }
    }

    fn truncate(&self, inode: InodeId, new_size: u64) -> Result<InodeAttr, VolumeClientError> {
        SharedVolumeMount::truncate(self, inode, new_size)
    }

    fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        SharedVolumeMount::poll_and_handle_recalls(self, poll_service)
    }

    fn export_mount_state(&self) -> VolumeMountSnapshot {
        SharedVolumeMount::export_mount_state(self)
    }
}

// ---------------------------------------------------------------------------
// Configuration & internal per-mount state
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
}

impl Default for VolumeFsConfig {
    fn default() -> Self {
        Self {
            fs_type: DEFAULT_VOLUME_FS_TYPE,
            revalidate_dentries: true,
            compact_tables: false,
            recall_wait_timeout: DEFAULT_RECALL_WAIT_TIMEOUT,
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
}

#[derive(Clone, Debug)]
struct CachedEntryMeta {
    /// Currently registered live VFS `Handle<Inode>` owning this `entry_meta` slot
    /// (`None` only between `create_entry_in_backing` and `on_entry_created`, or if
    /// `on_entry_renamed` cannot uniquely identify a live owner).
    inode: Option<Handle<Inode>>,
    vol_ino: InodeId,
    parent_vol_ino: InodeId,
    name: String,
    attr: InodeAttr,
}

#[derive(Clone, Debug)]
struct PendingLookup {
    parent_vol_ino: InodeId,
    name: String,
    attr: InodeAttr,
    /// Number of `lookup_with_thread` calls for this `vol_ino` not yet paired with
    /// `on_lookup_complete`.
    in_flight: u32,
}

type PendingRenameKey = (u64, Vec<u8>, u64, Vec<u8>);

#[derive(Default)]
struct InodeMapState {
    /// Maps VFS `InodeMeta::ino` -> volume `InodeId`.
    vfs_to_vol: HashMap<u64, InodeId>,
    /// Reverse index of volume `InodeId` -> active VFS `InodeMeta::ino`s (typically 1;
    /// at most 2 briefly during a `revalidate` overlap between a locally-created inode
    /// and a re-materialized one). Enables O(1) updates in `update_cached_attr_for_vol_ino`.
    vol_to_vfs: HashMap<InodeId, Vec<u64>>,
    /// Maps packed regular-file `InodeMeta::backend_id` -> volume `InodeId`.
    backend_to_vol: HashMap<u64, InodeId>,
    /// Reverse cache of volume `InodeId` -> packed `backend_id` (for regular files).
    vol_to_backend: HashMap<InodeId, u64>,
    /// Live materialized VFS `Handle<Inode>`s -> `backend_id` (`0` for non-regular) per
    /// volume `InodeId`. Prevents a stale purged inode's `on_inode_free_with_thread` from
    /// removing mappings still used by another live inode, ensures remotely-unlinked inodes
    /// (`nlink > 0` on purge) release their map entries once their last live handle frees,
    /// and cleans up per-inode `backend_id`s when two live handles carry different IDs.
    live_vol_inodes: HashMap<InodeId, HashMap<Handle<Inode>, u64>>,
    /// Cached parent + name + last observed attributes per VFS `ino` (for `revalidate`).
    entry_meta: HashMap<u64, CachedEntryMeta>,
    /// Staged lookup results keyed by volume `InodeId`, written by `lookup_with_thread`,
    /// committed by `register_or_get_inode`, and removed by `on_lookup_complete`.
    /// Two concurrent cold lookups of the same inode with a remote change between them
    /// overwrite the single staged entry, so the committed record can carry the later
    /// lookup's name and attributes while the accepted inode holds the earlier ones.
    pending_lookups: HashMap<InodeId, PendingLookup>,
    /// Resulting `(new_parent_vol_ino, attr)` stashed by `rename_entry_in_backing` (keyed by
    /// `(old_parent_ino, old_name, new_parent_ino, new_name)` so concurrent lock-free renames
    /// to the same destination never collide) and consumed purely in memory by
    /// `on_entry_renamed` (zero RPCs under `DentryRow` locks).
    pending_rename_attrs: HashMap<PendingRenameKey, (InodeId, InodeAttr)>,
    /// Prepared directory non-emptiness results for `rmdir` / dir-replacing `rename`.
    dir_non_empty: HashMap<u64, bool>,
}

impl InodeMapState {
    fn stage_pending_lookup(&mut self, parent_vol_ino: InodeId, name: String, attr: InodeAttr) {
        let vol_ino = attr.inode;
        if let Some(existing) = self.pending_lookups.get_mut(&vol_ino) {
            existing.parent_vol_ino = parent_vol_ino;
            existing.name = name;
            existing.attr = attr;
            existing.in_flight = existing.in_flight.saturating_add(1);
            return;
        }
        self.pending_lookups.insert(
            vol_ino,
            PendingLookup {
                parent_vol_ino,
                name,
                attr,
                in_flight: 1,
            },
        );
    }
    fn link_vfs_to_vol(&mut self, vfs_ino: u64, vol_ino: InodeId) {
        if let Some(prev_vol) = self.vfs_to_vol.insert(vfs_ino, vol_ino)
            && prev_vol != vol_ino
        {
            self.unlink_vol_to_vfs(prev_vol, vfs_ino);
        }
        let entries = self.vol_to_vfs.entry(vol_ino).or_default();
        if !entries.contains(&vfs_ino) {
            entries.push(vfs_ino);
        }
    }

    fn unlink_vol_to_vfs(&mut self, vol_ino: InodeId, vfs_ino: u64) {
        if let Some(entries) = self.vol_to_vfs.get_mut(&vol_ino) {
            entries.retain(|&id| id != vfs_ino);
            if entries.is_empty() {
                self.vol_to_vfs.remove(&vol_ino);
            }
        }
    }

    fn register_live_inode(&mut self, vol_ino: InodeId, inode: Handle<Inode>, backend_id: u64) {
        if inode.is_valid() {
            self.live_vol_inodes
                .entry(vol_ino)
                .or_default()
                .insert(inode, backend_id);
        }
    }

    /// Remove `inode` from `live_vol_inodes[vol_ino]`; returns
    /// `(no_live_vol_handles, backend_id_still_live, replacement_backend_id)`.
    fn unregister_live_inode(
        &mut self,
        vol_ino: InodeId,
        inode: Handle<Inode>,
        backend_id: u64,
    ) -> (bool, bool, Option<u64>) {
        let Some(handles) = self.live_vol_inodes.get_mut(&vol_ino) else {
            return (true, false, None);
        };
        handles.remove(&inode);
        if handles.is_empty() {
            self.live_vol_inodes.remove(&vol_ino);
            (true, false, None)
        } else {
            let still_live = backend_id != 0 && handles.values().any(|&b| b == backend_id);
            let replacement = handles.values().copied().find(|&b| b != 0);
            (false, still_live, replacement)
        }
    }
}

#[cfg(test)]
type LookupHook = Arc<dyn Fn(u64) + Send + Sync>;

struct VolumeFsState {
    mount_id: u32,
    config: VolumeFsConfig,
    mount: Arc<dyn VolumeMountOps>,
    next_local_token: AtomicU64,
    table: RwLock<InodeMapState>,
    /// Per-`vol_ino` serialization locks for atomic `O_APPEND` writes and concurrent
    /// open/flush/release lease transitions on the same inode.
    /// Always acquired strictly outside `table`, `mounts`, `opens`, and
    /// `SharedVolumeMount::cache`.
    inode_io_locks: Mutex<HashMap<InodeId, Arc<Mutex<()>>>>,
    last_error: Mutex<Option<VolumeClientError>>,
    #[cfg(test)]
    after_lookup_hook: Mutex<Option<LookupHook>>,
    #[cfg(test)]
    on_lookup_complete_hook: Mutex<Option<LookupHook>>,
}

impl VolumeFsState {
    fn new(mount_id: u32, config: VolumeFsConfig, mount: Arc<dyn VolumeMountOps>) -> Self {
        let mut table = InodeMapState::default();
        table.link_vfs_to_vol(ROOT_INODE, ROOT_INODE);
        Self {
            mount_id,
            config,
            mount,
            next_local_token: AtomicU64::new(1),
            table: RwLock::new(table),
            inode_io_locks: Mutex::new(HashMap::new()),
            last_error: Mutex::new(None),
            #[cfg(test)]
            after_lookup_hook: Mutex::new(None),
            #[cfg(test)]
            on_lookup_complete_hook: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn fire_hook(slot: &Mutex<Option<LookupHook>>, ino: u64) {
        let hook = slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(hook) = hook {
            hook(ino);
        }
    }

    fn inode_io_lock(&self, vol_ino: InodeId) -> Arc<Mutex<()>> {
        let mut guard = self
            .inode_io_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(vol_ino)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn prune_inode_io_lock(&self, vol_ino: InodeId) {
        let mut guard = self
            .inode_io_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&vol_ino)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            guard.remove(&vol_ino);
        }
    }

    fn alloc_pending_backend_id(&self) -> u64 {
        let token = self.next_local_token.fetch_add(1, Ordering::Relaxed);
        pack_backend_id(self.mount_id, token)
    }

    fn get_or_alloc_backend_id(&self, vol_ino: InodeId) -> u64 {
        {
            let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&bid) = guard.vol_to_backend.get(&vol_ino) {
                return bid;
            }
        }
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&bid) = guard.vol_to_backend.get(&vol_ino) {
            return bid;
        }
        let bid = self.alloc_pending_backend_id();
        guard.vol_to_backend.insert(vol_ino, bid);
        guard.backend_to_vol.insert(bid, vol_ino);
        bid
    }

    fn resolve_vol_ino(&self, vfs_ino: u64) -> Option<InodeId> {
        if vfs_ino == ROOT_INODE {
            return Some(ROOT_INODE);
        }
        let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
        if let Some(&vol_ino) = guard.vfs_to_vol.get(&vfs_ino) {
            return Some(vol_ino);
        }
        if vfs_ino < LOCAL_INO_BASE {
            Some(vfs_ino)
        } else {
            None
        }
    }

    fn resolve_backend_id(&self, backend_id: u64) -> Option<InodeId> {
        let guard = self.table.read().unwrap_or_else(|e| e.into_inner());
        guard.backend_to_vol.get(&backend_id).copied()
    }

    fn record_error(&self, err: VolumeClientError) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
    }

    /// Execute `op`, waiting and retrying with bounded exponential backoff (`2 ms`..=`25 ms`)
    /// up to `self.config.recall_wait_timeout` when `op` returns `LeasePendingRecall` or
    /// `DirLeasePendingRecall`.
    ///
    /// Callers MUST NOT hold any `VolumeFs` or `VolumeFsRegistry` lock (`table`, `mounts`,
    /// `opens`, `inode_io_locks`, or a per-inode `io_lock`) across `retry_on_pending_recall`
    /// so sleeping never blocks concurrent VFS operations or recall handlers.
    fn retry_on_pending_recall<R>(
        &self,
        mut op: impl FnMut() -> Result<R, VolumeClientError>,
    ) -> Result<R, VolumeClientError> {
        let timeout = self.config.recall_wait_timeout;
        let mut last_err = match op() {
            Ok(v) => return Ok(v),
            Err(err) if !is_pending_recall(&err) || timeout.is_zero() => return Err(err),
            Err(err) => err,
        };
        let deadline = Instant::now().checked_add(timeout);
        let mut backoff = RECALL_WAIT_INITIAL_BACKOFF;
        loop {
            let sleep_for = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(last_err);
                    }
                    backoff.min(dl.saturating_duration_since(now))
                }
                None => backoff,
            };
            std::thread::sleep(sleep_for);
            match op() {
                Ok(v) => return Ok(v),
                Err(err) if !is_pending_recall(&err) => return Err(err),
                Err(err) => last_err = err,
            }
            backoff = backoff.saturating_mul(2).min(RECALL_WAIT_MAX_BACKOFF);
        }
    }

    fn update_cached_attr_for_vol_ino(&self, vol_ino: InodeId, attr: &InodeAttr) {
        let mut guard = self.table.write().unwrap_or_else(|e| e.into_inner());
        let Some(vfs_inos) = guard.vol_to_vfs.get(&vol_ino).cloned() else {
            return;
        };
        for vfs_ino in vfs_inos {
            if let Some(entry) = guard.entry_meta.get_mut(&vfs_ino)
                && entry.vol_ino == vol_ino
            {
                entry.attr = attr.clone();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Open file state & multi-mount FileOps dispatcher (`VolumeFsRegistry`)
// ---------------------------------------------------------------------------

struct OpenVolumeFile {
    state: Arc<VolumeFsState>,
    vol_ino: InodeId,
    handle: OpenHandle,
    closed: AtomicBool,
}

impl OpenVolumeFile {
    fn close_once(&self) -> Result<(), VolumeClientError> {
        if self
            .closed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.state.mount.close(self.handle)
        } else {
            Ok(())
        }
    }
}

/// Shared [`FileOps`] dispatcher supporting multiple mounted [`VolumeFs`] instances
/// inside a single [`Vfs`] (or across multiple [`Vfs`] instances).
///
/// Registered under [`VOLUME_FILE_KIND`]. Callers may use [`VolumeFsRegistry::global`]
/// (the default used by [`VolumeFs::mount_at`]) or create an isolated registry with
/// [`VolumeFsRegistry::new`].
pub struct VolumeFsRegistry {
    mounts: RwLock<HashMap<u32, Arc<VolumeFsState>>>,
    opens: RwLock<HashMap<u64, Arc<OpenVolumeFile>>>,
    registered_vfs: Mutex<Vec<Weak<Vfs>>>,
    next_open_token: AtomicU64,
}

impl VolumeFsRegistry {
    /// Create a new isolated [`VolumeFsRegistry`].
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            mounts: RwLock::new(HashMap::new()),
            opens: RwLock::new(HashMap::new()),
            registered_vfs: Mutex::new(Vec::new()),
            next_open_token: AtomicU64::new(1),
        })
    }

    /// Return the process-wide default [`VolumeFsRegistry`].
    ///
    /// Sharing this registry across [`VolumeFs::mount_at`] calls allows mounting multiple
    /// shared volumes into the same [`Vfs`] without colliding on [`VOLUME_FILE_KIND`].
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<VolumeFsRegistry>> = OnceLock::new();
        Arc::clone(GLOBAL.get_or_init(Self::new))
    }

    /// Register this dispatcher on `vfs` under [`VOLUME_FILE_KIND`].
    ///
    /// Returns `Ok(())` if `self` is already registered on `vfs`, or `Err(Errno::EEXIST)`
    /// if a different [`FileOps`] handler already occupies [`VOLUME_FILE_KIND`] on `vfs`.
    pub fn try_register_with_vfs(self: &Arc<Self>, vfs: &Arc<Vfs>) -> Result<(), Errno> {
        let mut reg = self
            .registered_vfs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reg.retain(|w| w.strong_count() > 0);
        let target = Arc::as_ptr(vfs);
        if reg.iter().any(|w| std::ptr::eq(w.as_ptr(), target)) {
            return Ok(());
        }
        vfs.try_register_file_ops(VOLUME_FILE_KIND, Arc::clone(self) as Arc<dyn FileOps>)?;
        reg.push(Arc::downgrade(vfs));
        Ok(())
    }

    /// Register this dispatcher on `vfs` under [`VOLUME_FILE_KIND`].
    ///
    /// Prefer [`Self::try_register_with_vfs`] when mounting multiple volumes onto the same
    /// [`Vfs`] (so re-registration with the same registry is idempotent and collisions with a
    /// distinct dispatcher fail cleanly with `Errno::EEXIST`).
    pub fn register_with_vfs(self: &Arc<Self>, vfs: &Vfs) {
        vfs.register_file_ops(VOLUME_FILE_KIND, Arc::clone(self) as Arc<dyn FileOps>);
    }

    fn register_mount(&self, state: Arc<VolumeFsState>) {
        self.mounts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(state.mount_id, state);
    }

    fn unregister_mount(&self, mount_id: u32) {
        self.mounts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&mount_id);
    }

    fn get_mount(&self, mount_id: u32) -> Result<Arc<VolumeFsState>, Errno> {
        self.mounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&mount_id)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    fn get_open(&self, open_token: u64) -> Result<Arc<OpenVolumeFile>, Errno> {
        self.opens
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&open_token)
            .cloned()
            .ok_or(Errno::EBADF)
    }

    fn sync_vfs_inode_after_write(&self, ctx: &FileOpContext<'_>, open: &OpenVolumeFile) {
        if let Ok(attr) = open
            .state
            .retry_on_pending_recall(|| open.state.mount.getattr(open.vol_ino))
        {
            open.state
                .update_cached_attr_for_vol_ino(open.vol_ino, &attr);
            if let Some(fs) = ctx.fs {
                let mtime_ns = ms_to_ns(attr.mtime_unix_ms);
                let _ = fs.update_inode_meta(ctx.inode, |m| {
                    m.size = attr.size;
                    m.mtime_ns = mtime_ns;
                    m.ctime_ns = mtime_ns;
                });
            }
        }
    }
}

impl FileOps for VolumeFsRegistry {
    fn on_open(
        &self,
        _thread: &RegisteredThread,
        inode_backend_id: u64,
        flags: FsOpenFlags,
    ) -> Result<(u64, u64), Errno> {
        let mount_id = unpack_mount_id(inode_backend_id);
        let state = self.get_mount(mount_id)?;
        let vol_ino = state
            .resolve_backend_id(inode_backend_id)
            .ok_or(Errno::ENOENT)?;

        // Note: `Vfs::open_target_pinned` already invokes `setattr_in_backing(..., size: Some(0))`
        // followed by `FsBacking::truncate_inode(..., 0)` for `O_TRUNC` on regular files before
        // calling `on_open`, so we pass `truncate: false` here to avoid issuing a redundant
        // `Truncate` RPC.
        let vol_flags = VolOpenFlags {
            read: flags.is_readable(),
            write: flags.is_writable(),
            truncate: false,
            append: flags.contains(FsOpenFlags::APPEND),
            requested_lease: None,
        };
        let io_lock = state.inode_io_lock(vol_ino);
        let handle = state
            .retry_on_pending_recall(|| {
                let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                state.mount.open(vol_ino, vol_flags)
            })
            .map_err(volume_err_to_errno)?;

        let open_token = self.next_open_token.fetch_add(1, Ordering::Relaxed);
        let open_file = Arc::new(OpenVolumeFile {
            state,
            vol_ino,
            handle,
            closed: AtomicBool::new(false),
        });
        self.opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(open_token, open_file);

        Ok((open_token, inode_backend_id))
    }

    fn abort_open(&self, _thread: &RegisteredThread, backend_id: u64, _backend_aux: u64) {
        let open = self
            .opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&backend_id);
        if let Some(open) = open {
            let _ = open.close_once();
        }
    }

    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        let off = ctx.offset.load(Ordering::Acquire);
        let bytes = open
            .state
            .retry_on_pending_recall(|| open.state.mount.read(open.handle, off, buf.len()))
            .map_err(volume_err_to_errno)?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        ctx.offset
            .store(off.saturating_add(n as u64), Ordering::Release);
        Ok(n)
    }

    fn pread(&self, ctx: &FileOpContext<'_>, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        let bytes = open
            .state
            .retry_on_pending_recall(|| open.state.mount.read(open.handle, offset, buf.len()))
            .map_err(volume_err_to_errno)?;
        let n = bytes.len().min(buf.len());
        buf[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        let (written, new_end) = if ctx.flags.contains(FsOpenFlags::APPEND) {
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            let (written, new_end) = open
                .state
                .retry_on_pending_recall(|| {
                    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    open.state
                        .mount
                        .write_append(open.handle, open.vol_ino, data)
                })
                .map_err(volume_err_to_errno)?;
            ctx.offset.store(new_end, Ordering::Release);
            (written, new_end)
        } else {
            let off = ctx.offset.load(Ordering::Acquire);
            let written = open
                .state
                .retry_on_pending_recall(|| open.state.mount.write(open.handle, off, data))
                .map_err(volume_err_to_errno)?;
            let new_end = off.saturating_add(written as u64);
            ctx.offset.store(new_end, Ordering::Release);
            (written, new_end)
        };
        let _ = new_end;
        self.sync_vfs_inode_after_write(ctx, &open);
        Ok(written)
    }

    fn pwrite(&self, ctx: &FileOpContext<'_>, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        let written = open
            .state
            .retry_on_pending_recall(|| open.state.mount.write(open.handle, offset, data))
            .map_err(volume_err_to_errno)?;
        self.sync_vfs_inode_after_write(ctx, &open);
        Ok(written)
    }

    fn lseek(&self, ctx: &FileOpContext<'_>, whence: SeekFrom) -> Result<u64, Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let cur = ctx.offset.load(Ordering::Acquire);
        let next = match whence {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => cur.checked_add_signed(delta).ok_or(Errno::EINVAL)?,
            SeekFrom::End(delta) => {
                let open = self.get_open(ctx.backend_id)?;
                let len = open
                    .state
                    .retry_on_pending_recall(|| open.state.mount.getattr(open.vol_ino))
                    .map_err(volume_err_to_errno)?
                    .size;
                len.checked_add_signed(delta).ok_or(Errno::EINVAL)?
            }
        };
        ctx.offset.store(next, Ordering::Release);
        Ok(next)
    }

    fn poll_readiness(&self, _ctx: &FileOpContext<'_>) -> PollEvents {
        PollEvents::IN | PollEvents::OUT
    }

    fn flush(&self, ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) || !ctx.flags.is_writable() {
            return Ok(());
        }
        let Ok(open) = self.get_open(ctx.backend_id) else {
            return Ok(());
        };
        // Match `SharedVolumeMount::close` V3 semantics on plain `close(2)`:
        // - Unpublished files created under an active directory lease stay batched inside
        //   the directory lease (zero per-file RPCs) until batch cap/age, explicit
        //   `sync_file`/`sync_dir`/`sync_mount`, or dir-lease recall.
        // - Published files publish any dirty extents for close-to-open visibility across
        //   sandboxes and dup'd FDs WITHOUT forcing `uploader.sync_durable()` (which
        //   belongs to explicit `fsync`/`sync_file`, not plain `close(2)`).
        // Serialized per `vol_ino` outside `table` and `SharedVolumeMount::cache` locks so
        // concurrent `close(2)` / `O_APPEND` on the same file cannot race two `Publish` RPCs
        // with stale extent base versions, and publish errors propagate to `close(2)`.
        {
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            open.state
                .retry_on_pending_recall(|| {
                    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !open.state.mount.is_unpublished_dir_file(open.vol_ino)
                        && open.state.mount.needs_publish(open.vol_ino)
                    {
                        open.state.mount.publish_dirty(open.vol_ino)?;
                    }
                    Ok(())
                })
                .map_err(volume_err_to_errno)?;
        }
        self.sync_vfs_inode_after_write(ctx, &open);
        Ok(())
    }

    fn fsync(&self, ctx: &FileOpContext<'_>, _datasync: bool) -> Result<(), Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let open = self.get_open(ctx.backend_id)?;
        {
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            open.state
                .retry_on_pending_recall(|| {
                    let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
                    open.state.mount.fsync_file(open.vol_ino)
                })
                .map_err(volume_err_to_errno)?;
        }
        if let Some(attr) = open.state.mount.cached_attr(open.vol_ino) {
            open.state
                .update_cached_attr_for_vol_ino(open.vol_ino, &attr);
            if let Some(fs) = ctx.fs {
                let mtime_ns = ms_to_ns(attr.mtime_unix_ms);
                let _ = fs.update_inode_meta(ctx.inode, |m| {
                    m.size = attr.size;
                    m.mtime_ns = mtime_ns;
                    m.ctime_ns = mtime_ns;
                });
            }
        }
        Ok(())
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return;
        }
        let open = self
            .opens
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ctx.backend_id);
        if let Some(open) = open {
            let io_lock = open.state.inode_io_lock(open.vol_ino);
            let _io_guard = io_lock.lock().unwrap_or_else(|e| e.into_inner());
            // A failed close keeps its dirty pages; `sync_mount` reports what is left at exit.
            let _ = open.close_once();
        }
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let dev = ctx.fs.map_or(0, |f| f.id().raw());
        let attr = if ctx.flags.contains(FsOpenFlags::PATH) {
            let mount_id = unpack_mount_id(ctx.backend_id);
            let state = self.get_mount(mount_id)?;
            let vol_ino = state
                .resolve_backend_id(ctx.backend_id)
                .ok_or(Errno::ENOENT)?;
            state
                .retry_on_pending_recall(|| state.mount.getattr(vol_ino))
                .map_err(volume_err_to_errno)?
        } else {
            let open = self.get_open(ctx.backend_id)?;
            open.state
                .retry_on_pending_recall(|| open.state.mount.getattr(open.vol_ino))
                .map_err(volume_err_to_errno)?
        };
        let mut st = attr_to_stat(dev, &attr);
        // Match the VFS `InodeMeta::ino` so `stat(path).ino == fstat(fd).ino` agrees with
        // the VFS inode metadata (volume regular files carry their volume-assigned `InodeId`).
        if let Some(fs) = ctx.fs
            && let Ok(vfs_st) = fs.stat_inode(ctx.inode)
        {
            st.ino = vfs_st.ino;
        }
        Ok(st)
    }

    fn readdir(&self, ctx: &FileOpContext<'_>, _max_entries: usize) -> Result<Vec<Dirent>, Errno> {
        if ctx.flags.contains(FsOpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        Err(Errno::ENOTDIR)
    }
}

// ---------------------------------------------------------------------------
// FsBacking implementation
// ---------------------------------------------------------------------------

struct VolumeFsBacking {
    state: Arc<VolumeFsState>,
    registry: Arc<VolumeFsRegistry>,
}

impl Drop for VolumeFsBacking {
    fn drop(&mut self) {
        self.registry.unregister_mount(self.state.mount_id);
    }
}

impl FsBacking for VolumeFsBacking {
    fn supports_lookup_miss(&self) -> bool {
        true
    }

    fn allows_namespace_mutations(&self) -> bool {
        true
    }

    fn allows_hard_links(&self) -> bool {
        false
    }

    fn needs_revalidate(&self) -> bool {
        self.state.config.revalidate_dentries
    }

    fn revalidate(&self, _thread: &RegisteredThread, ino: u64) -> Revalidated {
        if ino == ROOT_INODE {
            return Revalidated::Valid;
        }
        let cached = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            guard.entry_meta.get(&ino).cloned()
        };
        let Some(cached) = cached else {
            return Revalidated::Stale;
        };
        let Ok(raw_fresh) = self.state.retry_on_pending_recall(|| {
            self.state.mount.lookup(cached.parent_vol_ino, &cached.name)
        }) else {
            return Revalidated::Stale;
        };
        let fresh = self.state.mount.effective_attr(raw_fresh);
        if fresh.inode != cached.vol_ino || fresh.kind != cached.attr.kind {
            return Revalidated::Stale;
        }
        if fresh.size == cached.attr.size
            && fresh.mtime_unix_ms == cached.attr.mtime_unix_ms
            && fresh.nlink == cached.attr.nlink
            && fresh.mode == cached.attr.mode
            && fresh.uid == cached.attr.uid
            && fresh.gid == cached.attr.gid
        {
            return Revalidated::Valid;
        }
        if fresh.kind != VolFileKind::Directory {
            return Revalidated::Stale;
        }
        // A directory's attributes change whenever an entry under it does, the mount's own
        // included. It is still the same directory and what is cached under it still holds,
        // so the kernel keeps it and takes the new attributes.
        let mtime_ns = ms_to_ns(fresh.mtime_unix_ms);
        let attrs = BackingAttrs {
            mode: fresh.mode,
            uid: fresh.uid,
            gid: fresh.gid,
            nlink: fresh.nlink,
            size: fresh.size,
            atime_ns: Some(ms_to_ns(fresh.atime_unix_ms)),
            mtime_ns: Some(mtime_ns),
            ctime_ns: Some(mtime_ns),
        };
        // A record that changed while the request was out was written by something newer than
        // this answer (the mount's own `chmod`), and the kernel already has those values.
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        match guard.entry_meta.get_mut(&ino) {
            Some(meta)
                if meta.vol_ino == cached.vol_ino
                    && meta.parent_vol_ino == cached.parent_vol_ino
                    && meta.name == cached.name
                    && meta.attr == cached.attr =>
            {
                meta.attr = fresh;
                Revalidated::Fresh(attrs)
            }
            Some(_) => Revalidated::Valid,
            None => Revalidated::Stale,
        }
    }

    fn lookup_with_thread(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
    ) -> Result<Option<(BackingEntry, BackingMetaExtra)>, Errno> {
        let Ok(name_str) = core::str::from_utf8(name) else {
            return Ok(None);
        };
        let Some(parent_vol_ino) = self.state.resolve_vol_ino(parent_ino) else {
            return Ok(None);
        };
        let attr = match self
            .state
            .retry_on_pending_recall(|| self.state.mount.lookup(parent_vol_ino, name_str))
        {
            Ok(a) => self.state.mount.effective_attr(a),
            Err(VolumeClientError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(volume_err_to_errno(e)),
        };

        let backend_id = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            let backend_id = if attr.kind == VolFileKind::Regular {
                guard
                    .vol_to_backend
                    .get(&attr.inode)
                    .copied()
                    .unwrap_or_else(|| self.state.alloc_pending_backend_id())
            } else {
                0
            };
            // A directory the kernel cannot detach while it has cached children keeps its
            // dentry and this lookup is discarded. Refresh the attributes of the record that
            // already describes this same entry, or it would never revalidate again.
            if attr.kind == VolFileKind::Directory
                && let Some(meta) = guard.entry_meta.get_mut(&attr.inode)
                && meta.vol_ino == attr.inode
                && meta.parent_vol_ino == parent_vol_ino
                && meta.name == name_str
            {
                meta.attr = attr.clone();
            }
            guard.stage_pending_lookup(parent_vol_ino, name_str.to_owned(), attr.clone());
            backend_id
        };

        let entry = BackingEntry {
            ino: attr.inode,
            mode: full_posix_mode(attr.kind, attr.mode),
            uid: attr.uid,
            gid: attr.gid,
            nlink: attr.nlink,
            size: attr.size,
            rdev: 0,
            file_kind: vol_kind_to_fs_file_kind(attr.kind),
            backend_id,
            symlink_target: attr.symlink_target,
        };
        let atime_ns = ms_to_ns(attr.atime_unix_ms);
        let mtime_ns = ms_to_ns(attr.mtime_unix_ms);
        let extra = BackingMetaExtra {
            atime_ns: Some(atime_ns),
            mtime_ns: Some(mtime_ns),
            ctime_ns: Some(mtime_ns),
            content: Handle::INVALID,
            existing_inode: None,
            evictable: Some(true),
        };
        #[cfg(test)]
        VolumeFsState::fire_hook(&self.state.after_lookup_hook, entry.ino);
        Ok(Some((entry, extra)))
    }

    fn register_or_get_inode(
        &self,
        _pin: &rvisor_kernel_table::OnlinePin<'_>,
        fs: &Filesystem,
        ino: u64,
        candidate: Handle<Inode>,
    ) -> Option<Handle<Inode>> {
        if candidate.is_valid() {
            // Read the candidate's backend_id before acquiring `self.state.table` so
            // `table` stays a strict leaf lock (`DentryRow` 20 -> `FileContent` 50).
            let backend_id = fs
                .read_inode_meta(candidate)
                .ok()
                .filter(|m| m.file_kind == VOLUME_FILE_KIND.0)
                .map_or(0, |m| m.backend_id);
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = guard.pending_lookups.get(&ino).cloned() {
                let vol_ino = pending.attr.inode;
                guard.link_vfs_to_vol(ino, vol_ino);
                if backend_id != 0 {
                    guard.backend_to_vol.insert(backend_id, vol_ino);
                    guard.vol_to_backend.insert(vol_ino, backend_id);
                }
                guard.entry_meta.insert(
                    ino,
                    CachedEntryMeta {
                        inode: Some(candidate),
                        vol_ino,
                        parent_vol_ino: pending.parent_vol_ino,
                        name: pending.name,
                        attr: pending.attr,
                    },
                );
                guard.register_live_inode(vol_ino, candidate, backend_id);
            }
        }
        None
    }

    fn on_lookup_complete(&self, _thread: &RegisteredThread, ino: u64, _file_kind: FsFileKind) {
        {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = guard.pending_lookups.get_mut(&ino) {
                pending.in_flight = pending.in_flight.saturating_sub(1);
                if pending.in_flight == 0 {
                    guard.pending_lookups.remove(&ino);
                }
            }
        }
        #[cfg(test)]
        VolumeFsState::fire_hook(&self.state.on_lookup_complete_hook, ino);
    }

    fn readdir_entries(
        &self,
        _thread: &RegisteredThread,
        dir_ino: u64,
        _cached: &[Dirent],
    ) -> Result<Option<Vec<Dirent>>, Errno> {
        let Some(dir_vol_ino) = self.state.resolve_vol_ino(dir_ino) else {
            return Ok(None);
        };
        let entries = self
            .state
            .retry_on_pending_recall(|| self.state.mount.readdir(dir_vol_ino))
            .map_err(volume_err_to_errno)?;
        let out: Vec<Dirent> = entries
            .into_iter()
            .map(|e| Dirent {
                ino: e.inode,
                d_type: vol_kind_to_dtype(e.kind),
                name: e.name.into_bytes(),
            })
            .collect();

        Ok(Some(out))
    }

    fn prepare_regular_file(
        &self,
        _thread: &RegisteredThread,
        mode_perms: u32,
    ) -> Result<Option<(CreateInodeSpec, Handle<FileContent>)>, Errno> {
        let backend_id = self.state.alloc_pending_backend_id();
        let spec = CreateInodeSpec {
            mode: S_IFREG | (mode_perms & 0o7777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: VOLUME_FILE_KIND,
            backend_id,
            size: 0,
            symlink_target: None,
            evictable: Some(true),
            explicit_ino: None,
            content: Handle::INVALID,
        };
        Ok(Some((spec, Handle::INVALID)))
    }

    fn abort_regular_file(
        &self,
        _thread: &RegisteredThread,
        spec: &CreateInodeSpec,
        _content: Handle<FileContent>,
    ) {
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(vol_ino) = guard.backend_to_vol.remove(&spec.backend_id) {
            guard.vol_to_backend.remove(&vol_ino);
        }
    }

    fn exists_in_backing(&self, parent_ino: u64, name: &[u8]) -> Result<bool, Errno> {
        let Ok(name_str) = core::str::from_utf8(name) else {
            return Ok(false);
        };
        let Some(parent_vol_ino) = self.state.resolve_vol_ino(parent_ino) else {
            return Ok(false);
        };
        match self
            .state
            .retry_on_pending_recall(|| self.state.mount.lookup(parent_vol_ino, name_str))
        {
            Ok(_) => Ok(true),
            Err(VolumeClientError::NotFound(_)) => Ok(false),
            Err(e) => Err(volume_err_to_errno(e)),
        }
    }

    fn prepare_dir_emptiness(&self, dir_ino: u64) -> Result<(), Errno> {
        let Some(dir_vol_ino) = self.state.resolve_vol_ino(dir_ino) else {
            return Ok(());
        };
        let entries = self
            .state
            .retry_on_pending_recall(|| self.state.mount.readdir(dir_vol_ino))
            .map_err(volume_err_to_errno)?;
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.dir_non_empty.insert(dir_ino, !entries.is_empty());
        Ok(())
    }

    fn dir_has_live_backing_children(&self, dir_ino: u64) -> Result<bool, Errno> {
        let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.dir_non_empty.get(&dir_ino).copied().unwrap_or(false))
    }

    fn has_backing_mutations(&self) -> bool {
        true
    }

    fn create_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        spec: &CreateInodeSpec,
    ) -> Result<Option<BackingEntry>, Errno> {
        let name_str = core::str::from_utf8(name).map_err(|_| Errno::EINVAL)?;
        let parent_vol_ino = self
            .state
            .resolve_vol_ino(parent_ino)
            .ok_or(Errno::ENOENT)?;
        let perms = spec.mode & 0o7777;

        let mount = &self.state.mount;
        let attr = if is_reg(spec.mode) {
            self.state.retry_on_pending_recall(|| {
                mount.create(parent_vol_ino, name_str, perms, spec.uid, spec.gid)
            })
        } else if is_dir(spec.mode) {
            self.state.retry_on_pending_recall(|| {
                mount.mkdir(parent_vol_ino, name_str, perms, spec.uid, spec.gid)
            })
        } else if is_symlink(spec.mode) {
            let target = spec.symlink_target.as_deref().ok_or(Errno::EINVAL)?;
            self.state.retry_on_pending_recall(|| {
                mount.symlink(parent_vol_ino, name_str, target, perms, spec.uid, spec.gid)
            })
        } else {
            return Err(Errno::EOPNOTSUPP);
        }
        .map_err(volume_err_to_errno)?;
        let backend_id = if attr.kind == VolFileKind::Regular && spec.backend_id == 0 {
            self.state.get_or_alloc_backend_id(attr.inode)
        } else {
            spec.backend_id
        };
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.link_vfs_to_vol(attr.inode, attr.inode);
        if backend_id != 0 {
            guard.backend_to_vol.insert(backend_id, attr.inode);
            guard.vol_to_backend.insert(attr.inode, backend_id);
        }
        guard.entry_meta.insert(
            attr.inode,
            CachedEntryMeta {
                inode: None,
                vol_ino: attr.inode,
                parent_vol_ino,
                name: name_str.to_owned(),
                attr: attr.clone(),
            },
        );
        Ok(Some(BackingEntry {
            ino: attr.inode,
            mode: full_posix_mode(attr.kind, attr.mode),
            uid: attr.uid,
            gid: attr.gid,
            nlink: attr.nlink,
            size: attr.size,
            rdev: 0,
            file_kind: vol_kind_to_fs_file_kind(attr.kind),
            backend_id,
            symlink_target: attr.symlink_target,
        }))
    }

    fn remove_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        parent_ino: u64,
        name: &[u8],
        is_dir: bool,
    ) -> Result<(), Errno> {
        let name_str = core::str::from_utf8(name).map_err(|_| Errno::EINVAL)?;
        let parent_vol_ino = self
            .state
            .resolve_vol_ino(parent_ino)
            .ok_or(Errno::ENOENT)?;
        self.state
            .retry_on_pending_recall(|| self.state.mount.unlink(parent_vol_ino, name_str, is_dir))
            .map_err(volume_err_to_errno)
    }

    fn rename_entry_in_backing(
        &self,
        _thread: &RegisteredThread,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        if (flags & RENAME_EXCHANGE) != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        if (flags & RENAME_NOREPLACE) != 0 && self.exists_in_backing(new_parent_ino, new_name)? {
            return Err(Errno::EEXIST);
        }
        let old_name_str = core::str::from_utf8(old_name).map_err(|_| Errno::EINVAL)?;
        let new_name_str = core::str::from_utf8(new_name).map_err(|_| Errno::EINVAL)?;
        let old_parent_vol = self
            .state
            .resolve_vol_ino(old_parent_ino)
            .ok_or(Errno::ENOENT)?;
        let new_parent_vol = self
            .state
            .resolve_vol_ino(new_parent_ino)
            .ok_or(Errno::ENOENT)?;
        let attr = self
            .state
            .retry_on_pending_recall(|| {
                self.state
                    .mount
                    .rename(old_parent_vol, old_name_str, new_parent_vol, new_name_str)
            })
            .map_err(volume_err_to_errno)?;
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        guard.pending_rename_attrs.insert(
            (
                old_parent_ino,
                old_name.to_vec(),
                new_parent_ino,
                new_name.to_vec(),
            ),
            (new_parent_vol, attr),
        );
        Ok(())
    }

    fn setattr_in_backing(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        attr: &BackingSetattr,
    ) -> Result<(), Errno> {
        let vol_ino = self.state.resolve_vol_ino(ino).ok_or(Errno::ENOENT)?;
        let convert_time = |spec: UtimeSpec| -> Option<u64> {
            match spec {
                UtimeSpec::Omit => None,
                UtimeSpec::Now => Some(rvisor_kernel_core::host().realtime_nanos() / 1_000_000),
                UtimeSpec::Set(ns) => Some(ns / 1_000_000),
            }
        };
        let atime_unix_ms = convert_time(attr.atime);
        let mtime_unix_ms = convert_time(attr.mtime);

        let updated = if let Some(new_size) = attr.size
            && attr.mode.is_none()
            && attr.uid.is_none()
            && attr.gid.is_none()
            && atime_unix_ms.is_none()
            && mtime_unix_ms.is_none()
        {
            self.state
                .retry_on_pending_recall(|| self.state.mount.truncate(vol_ino, new_size))
                .map_err(volume_err_to_errno)?
        } else {
            self.state
                .retry_on_pending_recall(|| {
                    self.state.mount.setattr(
                        vol_ino,
                        attr.mode.map(|m| m & 0o7777),
                        attr.uid,
                        attr.gid,
                        attr.size,
                        mtime_unix_ms,
                        atime_unix_ms,
                    )
                })
                .map_err(volume_err_to_errno)?
        };
        self.state.update_cached_attr_for_vol_ino(vol_ino, &updated);
        Ok(())
    }

    /// Pure in-memory post-insert bookkeeping (zero volume RPCs under `DentryRow` lock).
    ///
    /// - Entries created via `create_entry_in_backing` attach their live `Handle<Inode>`.
    /// - If the volume inode is already attached (a create raced a concurrent rename or
    ///   unlink of the same name before `Filesystem::create_entry` re-acquired the parent
    ///   guard), record `VolumeClientError::InconsistentState` without mutating existing
    ///   volume mappings.
    fn on_entry_created(
        &self,
        _parent_ino: u64,
        _name: &[u8],
        child_ino: u64,
        child_inode: Handle<Inode>,
        _mode: u32,
        backend_id: u64,
    ) {
        let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
        if let Some(meta) = guard.entry_meta.get_mut(&child_ino) {
            if meta.inode.is_some() {
                let vol_ino = meta.vol_ino;
                drop(guard);
                self.state
                    .record_error(VolumeClientError::InconsistentState(format!(
                        "entry created for volume inode {vol_ino} that is already attached \
                         (create raced a rename or unlink of the same name)"
                    )));
                return;
            }
            meta.inode = child_inode.is_valid().then_some(child_inode);
            let vol_ino = meta.vol_ino;
            guard.register_live_inode(vol_ino, child_inode, backend_id);
        } else if let Some(vol_ino) = guard.vfs_to_vol.get(&child_ino).copied().or_else(|| {
            (backend_id != 0)
                .then(|| guard.backend_to_vol.get(&backend_id).copied())
                .flatten()
        }) {
            drop(guard);
            self.state
                .record_error(VolumeClientError::InconsistentState(format!(
                    "entry created for volume inode {vol_ino} that is already attached \
                     (create raced a rename or unlink of the same name)"
                )));
        }
    }

    /// Pure in-memory post-removal bookkeeping (zero volume RPCs under `DentryRow` lock).
    fn on_entry_removed(&self, _parent_ino: u64, _name: &[u8], child_ino: u64, _is_dir: bool) {
        let removed_vol_ino = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            let removed_meta = guard.entry_meta.remove(&child_ino);
            guard.dir_non_empty.remove(&child_ino);
            removed_meta
                .map(|m| m.vol_ino)
                .or_else(|| guard.vfs_to_vol.get(&child_ino).copied())
                .or_else(|| (child_ino != 0 && child_ino < LOCAL_INO_BASE).then_some(child_ino))
        };
        if let Some(vol_ino) = removed_vol_ino {
            self.state.mount.mark_inode_unlinked(vol_ino);
        }
    }

    /// Pure in-memory post-rename bookkeeping (zero volume RPCs under `DentryRow` locks).
    fn on_entry_renamed(
        &self,
        old_parent_ino: u64,
        old_name: &[u8],
        new_parent_ino: u64,
        new_name: &[u8],
        moved_ino: u64,
        replaced_ino: Option<u64>,
        _is_dir: bool,
    ) {
        let replaced_vol_ino = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());
            let replaced_vol_ino = if let Some(r_ino) = replaced_ino {
                let removed_meta = guard.entry_meta.remove(&r_ino);
                guard.dir_non_empty.remove(&r_ino);
                if r_ino != moved_ino {
                    removed_meta
                        .map(|m| m.vol_ino)
                        .or_else(|| guard.vfs_to_vol.get(&r_ino).copied())
                        .or_else(|| (r_ino != 0 && r_ino < LOCAL_INO_BASE).then_some(r_ino))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((new_parent_vol, attr)) = guard.pending_rename_attrs.remove(&(
                old_parent_ino,
                old_name.to_vec(),
                new_parent_ino,
                new_name.to_vec(),
            )) {
                let matches_moved = guard
                    .vfs_to_vol
                    .get(&moved_ino)
                    .is_none_or(|&existing_vol| existing_vol == attr.inode);
                if matches_moved {
                    let new_name_str = core::str::from_utf8(new_name)
                        .unwrap_or_default()
                        .to_owned();
                    let prev_inode = guard
                        .entry_meta
                        .get(&moved_ino)
                        .and_then(|e| e.inode)
                        .or_else(|| {
                            let live = guard.live_vol_inodes.get(&attr.inode)?;
                            if live.len() == 1 {
                                live.keys().next().copied()
                            } else {
                                None
                            }
                        });
                    guard.link_vfs_to_vol(moved_ino, attr.inode);
                    guard.entry_meta.insert(
                        moved_ino,
                        CachedEntryMeta {
                            inode: prev_inode,
                            vol_ino: attr.inode,
                            parent_vol_ino: new_parent_vol,
                            name: new_name_str,
                            attr,
                        },
                    );
                }
            }
            replaced_vol_ino
        };
        if let Some(vol_ino) = replaced_vol_ino {
            self.state.mount.mark_inode_unlinked(vol_ino);
        }
    }

    /// No-op: metadata mutations are already committed lock-free by [`Self::setattr_in_backing`].
    fn on_metadata_changed(
        &self,
        _thread: &RegisteredThread,
        _fs: &Filesystem,
        _ino: u64,
        _dentry: Option<Handle<Dentry>>,
        _meta: &InodeMeta,
    ) {
    }

    /// Sync local VFS `InodeMeta` after [`Self::setattr_in_backing`] already issued the single
    /// volume `Truncate` RPC (no second RPC!).
    fn truncate_inode(
        &self,
        _thread: &RegisteredThread,
        fs: &Filesystem,
        inode: Handle<Inode>,
        ino: u64,
        _backend_id: u64,
        new_len: u64,
    ) -> Result<bool, Errno> {
        let mtime_ns = {
            let guard = self.state.table.read().unwrap_or_else(|e| e.into_inner());
            if let Some(meta) = guard.entry_meta.get(&ino) {
                ms_to_ns(meta.attr.mtime_unix_ms)
            } else {
                rvisor_kernel_core::host().realtime_nanos()
            }
        };
        fs.update_inode_meta(inode, |m| {
            m.size = new_len;
            m.mtime_ns = mtime_ns;
            m.ctime_ns = mtime_ns;
        })?;
        Ok(true)
    }

    fn on_inode_free_with_thread(
        &self,
        _thread: &RegisteredThread,
        ino: u64,
        inode: Handle<Inode>,
        file_kind: FsFileKind,
        backend_id: u64,
        nlink: u32,
    ) {
        let prune_vol_ino = {
            let mut guard = self.state.table.write().unwrap_or_else(|e| e.into_inner());

            // Resolve `vol_ino` from `entry_meta`, `backend_to_vol`, or `vfs_to_vol` before
            // removing anything.
            let vol_ino = guard
                .entry_meta
                .get(&ino)
                .filter(|e| e.inode == Some(inode))
                .map(|e| e.vol_ino)
                .or_else(|| {
                    (backend_id != 0)
                        .then(|| guard.backend_to_vol.get(&backend_id).copied())
                        .flatten()
                })
                .or_else(|| guard.vfs_to_vol.get(&ino).copied());

            // Only remove `entry_meta[ino]` if `inode` is still the registered live owner;
            // never clobber a newly re-materialized inode sharing the same `ino` after a
            // `revalidate` purge.
            let owns_entry_meta = guard
                .entry_meta
                .get(&ino)
                .is_some_and(|e| e.inode == Some(inode));
            if owns_entry_meta {
                guard.entry_meta.remove(&ino);
                guard.dir_non_empty.remove(&ino);
            }
            // Check whether any other live VFS inode handle still references `vol_ino`
            // or carries `backend_id`.
            let (no_live_vol_handles, backend_id_still_live, replacement_backend_id) = match vol_ino
            {
                Some(v_ino) => guard.unregister_live_inode(v_ino, inode, backend_id),
                None => (true, false, None),
            };

            // Clean up `vfs_to_vol` / `vol_to_vfs` when this `ino` is no longer backed by
            // a live re-materialized entry (either we owned `entry_meta[ino]`, or `entry_meta`
            // is absent and no live handle owns it, or `ino` is a local-only inode).
            let entry_meta_owned_by_other = guard.entry_meta.contains_key(&ino);
            if !entry_meta_owned_by_other
                && (nlink == 0 || ino >= LOCAL_INO_BASE || no_live_vol_handles)
            {
                if let Some(removed_vol) = guard.vfs_to_vol.remove(&ino) {
                    guard.unlink_vol_to_vfs(removed_vol, ino);
                } else if let Some(v_ino) = vol_ino {
                    guard.unlink_vol_to_vfs(v_ino, ino);
                }
            }

            // Clean up `backend_to_vol` / `vol_to_backend` once no remaining live handle
            // carries `backend_id` (preserving shared IDs across revalidate overlap, while
            // reclaiming per-inode IDs and keeping `vol_to_backend` pointing at a live ID
            // when two live handles carry different IDs).
            if file_kind == VOLUME_FILE_KIND
                && backend_id != 0
                && !backend_id_still_live
                && let Some(mapped_vol) = guard.backend_to_vol.remove(&backend_id)
                && guard.vol_to_backend.get(&mapped_vol) == Some(&backend_id)
            {
                match replacement_backend_id {
                    Some(other_bid) => {
                        guard.vol_to_backend.insert(mapped_vol, other_bid);
                    }
                    None => {
                        guard.vol_to_backend.remove(&mapped_vol);
                    }
                }
            }

            if no_live_vol_handles { vol_ino } else { None }
        };

        if let Some(v_ino) = prune_vol_ino {
            self.state.prune_inode_io_lock(v_ino);
        }
    }
}

// ---------------------------------------------------------------------------
// Public VolumeFs & VolumeFsHandle API
// ---------------------------------------------------------------------------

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

    /// Returns whether this mount holds any local-only symlinks.
    pub fn has_local_symlinks(&self) -> bool {
        self.volume_fs.has_local_symlinks()
    }

    /// Drain and handle any pending file or directory lease recalls.
    pub fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        self.volume_fs.poll_and_handle_recalls(poll_service)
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

    /// Returns whether this mount holds any local-only symlinks.
    pub fn has_local_symlinks(&self) -> bool {
        false
    }

    /// Drain pushed recall notices (and optionally poll the volume service) and handle them.
    pub fn poll_and_handle_recalls(
        &self,
        poll_service: bool,
    ) -> Result<Vec<RecallOutcome>, VolumeClientError> {
        self.state.mount.poll_and_handle_recalls(poll_service)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mount::MountConfig;
    use crate::proto::{RecallNotice, VolumeRequest, VolumeRequestEnvelope, VolumeResponse};
    use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
    use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch};

    #[repr(C, align(4096))]
    #[derive(Clone)]
    struct AlignedPage([u8; 4096]);

    struct UnitTestHost {
        next_id: AtomicU64,
        monotonic_ns: AtomicU64,
        regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    }

    impl UnitTestHost {
        fn new() -> Self {
            Self {
                next_id: AtomicU64::new(1),
                monotonic_ns: AtomicU64::new(1_000_000_000),
                regions: Mutex::new(HashMap::new()),
            }
        }
    }

    impl Host for UnitTestHost {
        fn page_size(&self) -> usize {
            4096
        }

        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            if len == 0 {
                return Err(HostError::InvalidArgument);
            }
            let pages = len.div_ceil(4096);
            let actual_len = pages * 4096;
            let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
            let base = backing.as_ptr() as usize;
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
            self.regions.lock().unwrap().insert(id, backing);
            Ok(HostRegion {
                id,
                base,
                len: actual_len,
            })
        }

        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }

        fn map_readonly_private(
            &self,
            _source_id: u64,
            _offset: u64,
            _len: usize,
        ) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }

        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.regions
                .lock()
                .unwrap()
                .remove(&region)
                .ok_or(HostError::NotFound)?;
            Ok(())
        }

        fn discard_pages(
            &self,
            _region: RegionId,
            _page_offset: usize,
            _page_count: usize,
        ) -> Result<(), HostError> {
            Ok(())
        }

        fn dirty_pages(
            &self,
            _region: RegionId,
            _page_offset: usize,
            _page_count: usize,
            _bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            Err(HostError::Unsupported)
        }

        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(0x5a);
            Ok(())
        }

        fn monotonic_nanos(&self) -> u64 {
            self.monotonic_ns.fetch_add(1_000_000, Ordering::AcqRel)
        }

        fn boottime_nanos(&self) -> u64 {
            self.monotonic_nanos()
        }

        fn realtime_nanos(&self) -> u64 {
            1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
        }

        fn write_console(&self, _bytes: &[u8]) {}
    }

    fn ensure_unit_host() {
        static HOST: OnceLock<UnitTestHost> = OnceLock::new();
        let h = HOST.get_or_init(UnitTestHost::new);
        let _ = init_host(h);
    }

    struct StubDirRevokeTransport;

    impl VolumeTransport for StubDirRevokeTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            match envelope.request {
                VolumeRequest::OpenSession { .. } => Ok(VolumeResponse::SessionOpened {
                    session_id: 1,
                    leader_term: LeaderTerm(1),
                    revoked_leases: Vec::new(),
                }),
                VolumeRequest::AcquireDirLease {
                    reserved_ino_count, ..
                } => Ok(VolumeResponse::DirLeaseGranted {
                    ownership: Default::default(),
                    epoch: 1,
                    ino_start: 100,
                    ino_count: reserved_ino_count.max(1),
                }),
                VolumeRequest::PublishDirBatch {
                    dir_inode, epoch, ..
                } => Err(VolumeClientError::StaleLeaseEpoch {
                    inode: dir_inode,
                    expected: None,
                    provided: epoch,
                }),
                other => Err(VolumeClientError::Unsupported(format!(
                    "unexpected request in unit test: {other:?}"
                ))),
            }
        }

        fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
            Ok(Vec::new())
        }
    }

    struct StubBlobs;

    impl BlobUploader for StubBlobs {
        fn upload_extent_data(
            &self,
            _bytes: &[u8],
        ) -> Result<(BlobId, u32, u32), VolumeClientError> {
            Err(VolumeClientError::Unsupported("no blob upload".into()))
        }

        fn sync_durable(&self) -> Result<(), VolumeClientError> {
            Ok(())
        }
    }

    impl BlobReader for StubBlobs {
        fn read_extent(
            &self,
            _blob: &BlobId,
            _offset: u32,
            _len: u32,
        ) -> Result<Vec<u8>, VolumeClientError> {
            Err(VolumeClientError::Unsupported("no blob read".into()))
        }
    }

    #[test]
    fn last_error_reports_both_recorded_error_and_discarded_dir_ops() {
        ensure_unit_host();
        let quiescence = Arc::new(QuiescenceDomain::new());
        let thread = quiescence.register();

        let mount = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(42, JobId::new(1, 1), PlacementEpoch(1)),
                StubDirRevokeTransport,
                StubBlobs,
                StubBlobs,
            )
            .unwrap(),
        );
        mount.acquire_dir_lease(ROOT_INODE).unwrap();
        mount.mkdir(ROOT_INODE, "lost_dir", 0o755, 0, 0).unwrap();
        let _ = mount.flush_dir_batch(ROOT_INODE);

        let vol_fs = VolumeFs::new_with_options(
            Arc::clone(&quiescence),
            &thread,
            mount,
            VolumeFsConfig::compact(),
            VolumeFsRegistry::new(),
        )
        .unwrap();

        vol_fs
            .state
            .record_error(VolumeClientError::InconsistentState(
                "recorded local invariant error".into(),
            ));

        let peek = vol_fs
            .last_error()
            .expect("last_error() must return combined error");
        let peek_msg = peek.to_string();
        assert!(
            peek_msg.contains("recorded local invariant error")
                && peek_msg.contains("discarded")
                && peek_msg.contains("; "),
            "last_error() must report both recorded error and discard joined with '; ', got: {peek_msg}"
        );

        // Non-destructive: calling last_error() again returns the same combined error.
        assert_eq!(vol_fs.last_error(), Some(peek.clone()));

        // take_last_error() returns the exact same combined error and clears both.
        assert_eq!(vol_fs.take_last_error(), Some(peek));
        assert!(vol_fs.last_error().is_none());
    }

    // -----------------------------------------------------------------------
    // Backing-level unit tests for lookup / rename / revalidate / free
    // -----------------------------------------------------------------------

    #[derive(Clone)]
    struct UnitServerInode {
        attr: InodeAttr,
        children: HashMap<String, InodeId>,
        extents: Vec<crate::proto::Extent>,
    }

    struct UnitMockServerState {
        next_ino: InodeId,
        next_epoch: u64,
        clock_ms: u64,
        publish_dir_batch_calls: usize,
        inodes: HashMap<InodeId, UnitServerInode>,
        fail_lookup_once: HashSet<InodeId>,
    }

    struct UnitMockTransport {
        state: Mutex<UnitMockServerState>,
        after_lookup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl UnitMockTransport {
        fn new() -> Arc<Self> {
            let mut inodes = HashMap::new();
            inodes.insert(
                ROOT_INODE,
                UnitServerInode {
                    attr: InodeAttr {
                        symlink_target: None,
                        inode: ROOT_INODE,
                        parent: ROOT_INODE,
                        kind: VolFileKind::Directory,
                        mode: 0o755,
                        uid: 0,
                        gid: 0,
                        size: 0,
                        mtime_unix_ms: 1,
                        atime_unix_ms: 1,
                        nlink: 2,
                    },
                    children: HashMap::new(),
                    extents: Vec::new(),
                },
            );
            Arc::new(Self {
                state: Mutex::new(UnitMockServerState {
                    next_ino: 10,
                    next_epoch: 1,
                    clock_ms: 100,
                    publish_dir_batch_calls: 0,
                    fail_lookup_once: HashSet::new(),
                    inodes,
                }),
                after_lookup: Mutex::new(None),
            })
        }

        fn publish_dir_batch_calls(&self) -> usize {
            self.state.lock().unwrap().publish_dir_batch_calls
        }

        fn mutate_attr(&self, ino: InodeId, f: impl FnOnce(&mut InodeAttr)) {
            let mut st = self.state.lock().unwrap();
            let node = st.inodes.get_mut(&ino).expect("inode exists on server");
            f(&mut node.attr);
        }

        /// The next lookup that resolves to `ino` fails, as one does when the service cannot
        /// be reached: the only way a directory that is still the same one goes stale.
        fn fail_next_lookup_of(&self, ino: InodeId) {
            self.state.lock().unwrap().fail_lookup_once.insert(ino);
        }

        /// Runs `f` once, after the next lookup has its answer and before the caller sees it.
        fn after_next_lookup(&self, f: impl FnOnce() + Send + 'static) {
            *self.after_lookup.lock().unwrap() = Some(Box::new(f));
        }
    }

    impl VolumeTransport for UnitMockTransport {
        fn send_request(
            &self,
            envelope: VolumeRequestEnvelope,
        ) -> Result<VolumeResponse, VolumeClientError> {
            let mut st = self.state.lock().unwrap();
            let target = match &envelope.request {
                VolumeRequest::Symlink { target, .. } => Some(target.clone()),
                _ => None,
            };
            match envelope.request {
                VolumeRequest::OpenSession { .. } => Ok(VolumeResponse::SessionOpened {
                    session_id: 1,
                    leader_term: LeaderTerm(1),
                    revoked_leases: Vec::new(),
                }),
                VolumeRequest::Create {
                    parent,
                    name,
                    mode,
                    uid,
                    gid,
                    ..
                } => {
                    st.clock_ms += 1;
                    let now = st.clock_ms;
                    let ino = st.next_ino;
                    st.next_ino += 1;
                    let attr = InodeAttr {
                        symlink_target: None,
                        inode: ino,
                        parent,
                        kind: VolFileKind::Regular,
                        mode,
                        uid,
                        gid,
                        size: 0,
                        mtime_unix_ms: now,
                        atime_unix_ms: now,
                        nlink: 1,
                    };
                    st.inodes.insert(
                        ino,
                        UnitServerInode {
                            attr: attr.clone(),
                            children: HashMap::new(),
                            extents: Vec::new(),
                        },
                    );
                    if let Some(p) = st.inodes.get_mut(&parent) {
                        p.children.insert(name, ino);
                        p.attr.mtime_unix_ms = now;
                    }
                    Ok(VolumeResponse::Attr { attr })
                }
                VolumeRequest::Mkdir {
                    parent,
                    name,
                    mode,
                    uid,
                    gid,
                }
                | VolumeRequest::Symlink {
                    parent,
                    name,
                    mode,
                    uid,
                    gid,
                    ..
                } => {
                    st.clock_ms += 1;
                    let now = st.clock_ms;
                    let ino = st.next_ino;
                    st.next_ino += 1;
                    let attr = InodeAttr {
                        symlink_target: target.clone(),
                        inode: ino,
                        parent,
                        kind: if target.is_some() {
                            VolFileKind::Symlink
                        } else {
                            VolFileKind::Directory
                        },
                        mode,
                        uid,
                        gid,
                        size: target.as_ref().map_or(0, |t| t.len() as u64),
                        mtime_unix_ms: now,
                        atime_unix_ms: now,
                        nlink: if target.is_some() { 1 } else { 2 },
                    };
                    st.inodes.insert(
                        ino,
                        UnitServerInode {
                            attr: attr.clone(),
                            children: HashMap::new(),
                            extents: Vec::new(),
                        },
                    );
                    if let Some(p) = st.inodes.get_mut(&parent) {
                        p.children.insert(name, ino);
                        if target.is_none() {
                            p.attr.nlink += 1;
                        }
                        p.attr.mtime_unix_ms = now;
                    }
                    Ok(VolumeResponse::Attr { attr })
                }
                VolumeRequest::Unlink { parent, name, .. } => {
                    st.clock_ms += 1;
                    let now = st.clock_ms;
                    let child_ino = st
                        .inodes
                        .get_mut(&parent)
                        .and_then(|d| {
                            d.attr.mtime_unix_ms = now;
                            d.children.remove(&name)
                        })
                        .ok_or(VolumeClientError::NotFound(name))?;
                    st.inodes.remove(&child_ino);
                    Ok(VolumeResponse::Unlinked {
                        deleted_inode: child_ino,
                    })
                }
                VolumeRequest::Getattr { inode } => {
                    let node = st
                        .inodes
                        .get(&inode)
                        .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                    Ok(VolumeResponse::Getattr {
                        attr: node.attr.clone(),
                        extents: node.extents.clone(),
                        has_more_extents: false,
                    })
                }
                VolumeRequest::GetExtents {
                    inode,
                    after_offset,
                    ..
                } => {
                    let node = st
                        .inodes
                        .get(&inode)
                        .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                    let extents = node
                        .extents
                        .iter()
                        .filter(|e| after_offset.is_none_or(|off| e.file_offset > off))
                        .cloned()
                        .collect();
                    Ok(VolumeResponse::Extents {
                        size: node.attr.size,
                        extents,
                        has_more: false,
                    })
                }
                VolumeRequest::Readdir { dir } => {
                    let child_ids: Vec<(String, InodeId)> = st
                        .inodes
                        .get(&dir)
                        .ok_or_else(|| VolumeClientError::NotFound(dir.to_string()))?
                        .children
                        .iter()
                        .map(|(n, &id)| (n.clone(), id))
                        .collect();
                    let entries = child_ids
                        .into_iter()
                        .filter_map(|(name, inode)| {
                            st.inodes.get(&inode).map(|n| DirEntry {
                                name,
                                inode,
                                kind: n.attr.kind,
                            })
                        })
                        .collect();
                    Ok(VolumeResponse::Readdir { entries })
                }
                VolumeRequest::AcquireLease { inode, .. } => {
                    let epoch = st.next_epoch;
                    st.next_epoch += 1;
                    let node = st
                        .inodes
                        .get(&inode)
                        .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                    Ok(VolumeResponse::LeaseGranted {
                        epoch,
                        size: node.attr.size,
                        extents: node.extents.clone(),
                        has_more_extents: false,
                    })
                }
                VolumeRequest::ReleaseLease { .. } => Ok(VolumeResponse::Unit),
                VolumeRequest::Publish {
                    inode,
                    deltas,
                    mtime_unix_ms,
                    ..
                } => {
                    let node = st
                        .inodes
                        .get_mut(&inode)
                        .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                    let mut committed_versions = Vec::new();
                    for delta in deltas {
                        let d_start = delta.file_offset;
                        let d_end = d_start.saturating_add(delta.len);
                        if d_end > node.attr.size {
                            node.attr.size = d_end;
                        }
                        let mut max_prev_ver = 0u64;
                        let mut next_extents = Vec::with_capacity(node.extents.len() + 2);
                        for existing in node.extents.drain(..) {
                            let e_start = existing.file_offset;
                            let e_end = e_start.saturating_add(existing.len);
                            if e_end <= d_start || e_start >= d_end {
                                next_extents.push(existing);
                                continue;
                            }
                            max_prev_ver = max_prev_ver.max(existing.version);
                            if e_start < d_start
                                && let crate::proto::ExtentBacking::Blob(slice) = &existing.backing
                            {
                                let left_len = d_start - e_start;
                                next_extents.push(crate::proto::Extent {
                                    file_offset: e_start,
                                    len: left_len,
                                    backing: crate::proto::ExtentBacking::Blob(
                                        crate::proto::BlobSlice {
                                            blob_id: slice.blob_id,
                                            offset: slice.offset,
                                            len: left_len as u32,
                                        },
                                    ),
                                    version: existing.version,
                                });
                            }
                            if e_end > d_end
                                && let crate::proto::ExtentBacking::Blob(slice) = &existing.backing
                            {
                                let right_rel = (d_end - e_start) as u32;
                                let right_len = e_end - d_end;
                                next_extents.push(crate::proto::Extent {
                                    file_offset: d_end,
                                    len: right_len,
                                    backing: crate::proto::ExtentBacking::Blob(
                                        crate::proto::BlobSlice {
                                            blob_id: slice.blob_id,
                                            offset: slice.offset + right_rel,
                                            len: right_len as u32,
                                        },
                                    ),
                                    version: existing.version,
                                });
                            }
                        }
                        let new_ver = max_prev_ver + 1;
                        next_extents.push(crate::proto::Extent {
                            file_offset: d_start,
                            len: delta.len,
                            backing: delta.backing,
                            version: new_ver,
                        });
                        next_extents.sort_by_key(|e| e.file_offset);
                        node.extents = next_extents;
                        committed_versions.push((d_start, new_ver));
                    }
                    node.attr.mtime_unix_ms = mtime_unix_ms.max(node.attr.mtime_unix_ms + 1);
                    Ok(VolumeResponse::Publish {
                        new_size: node.attr.size,
                        committed_versions,
                    })
                }
                VolumeRequest::Truncate {
                    inode,
                    new_size,
                    mtime_unix_ms,
                    ..
                } => {
                    let node = st
                        .inodes
                        .get_mut(&inode)
                        .ok_or_else(|| VolumeClientError::NotFound(inode.to_string()))?;
                    node.attr.size = new_size;
                    node.attr.mtime_unix_ms = mtime_unix_ms.max(node.attr.mtime_unix_ms + 1);
                    if new_size == 0 {
                        node.extents.clear();
                    }
                    Ok(VolumeResponse::Attr {
                        attr: node.attr.clone(),
                    })
                }
                VolumeRequest::Lookup { parent, name } => {
                    let child_ino = *st
                        .inodes
                        .get(&parent)
                        .and_then(|d| d.children.get(&name))
                        .ok_or_else(|| VolumeClientError::NotFound(name.clone()))?;
                    if st.fail_lookup_once.remove(&child_ino) {
                        return Err(VolumeClientError::NotFound(name));
                    }
                    let attr = st
                        .inodes
                        .get(&child_ino)
                        .ok_or(VolumeClientError::NotFound(name))?
                        .attr
                        .clone();
                    drop(st);
                    if let Some(f) = self.after_lookup.lock().unwrap().take() {
                        f();
                    }
                    Ok(VolumeResponse::Attr { attr })
                }
                VolumeRequest::Rename {
                    old_parent,
                    old_name,
                    new_parent,
                    new_name,
                } => {
                    let src_ino = st
                        .inodes
                        .get_mut(&old_parent)
                        .and_then(|d| d.children.remove(&old_name))
                        .ok_or(VolumeClientError::NotFound(old_name))?;
                    let replaced = st
                        .inodes
                        .get_mut(&new_parent)
                        .unwrap()
                        .children
                        .insert(new_name, src_ino)
                        .filter(|&r| r != src_ino);
                    if let Some(r_ino) = replaced {
                        st.inodes.remove(&r_ino);
                    }
                    let src = st.inodes.get_mut(&src_ino).unwrap();
                    src.attr.parent = new_parent;
                    Ok(VolumeResponse::Renamed {
                        attr: src.attr.clone(),
                        replaced_inode: replaced,
                    })
                }
                VolumeRequest::AcquireDirLease {
                    reserved_ino_count, ..
                } => {
                    let count = reserved_ino_count.max(1);
                    let epoch = st.next_epoch;
                    st.next_epoch += 1;
                    let ino_start = 100u64.max(st.next_ino);
                    st.next_ino = ino_start + u64::from(count);
                    Ok(VolumeResponse::DirLeaseGranted {
                        ownership: Default::default(),
                        epoch,
                        ino_start,
                        ino_count: count,
                    })
                }
                VolumeRequest::ReleaseDirLease { .. } => Ok(VolumeResponse::Unit),
                VolumeRequest::PublishDirBatch { ops, .. } => {
                    st.publish_dir_batch_calls += 1;
                    let mut applied = 0u32;
                    for op in ops {
                        let (parent, inode, name, mode, uid, gid, size, mtime_unix_ms, target) =
                            match op {
                                crate::proto::DirBatchOp::CreateFile {
                                    parent,
                                    inode,
                                    name,
                                    mode,
                                    uid,
                                    gid,
                                    size,
                                    mtime_unix_ms,
                                    ..
                                } => (
                                    parent,
                                    inode,
                                    name,
                                    mode,
                                    uid,
                                    gid,
                                    size,
                                    mtime_unix_ms,
                                    None,
                                ),
                                crate::proto::DirBatchOp::Symlink {
                                    parent,
                                    inode,
                                    name,
                                    mode,
                                    uid,
                                    gid,
                                    target,
                                    mtime_unix_ms,
                                } => (
                                    parent,
                                    inode,
                                    name,
                                    mode,
                                    uid,
                                    gid,
                                    target.len() as u64,
                                    mtime_unix_ms,
                                    Some(target),
                                ),
                                _ => continue,
                            };
                        let attr = InodeAttr {
                            kind: if target.is_some() {
                                VolFileKind::Symlink
                            } else {
                                VolFileKind::Regular
                            },
                            symlink_target: target,
                            inode,
                            parent,
                            mode,
                            uid,
                            gid,
                            size,
                            mtime_unix_ms,
                            atime_unix_ms: mtime_unix_ms,
                            nlink: 1,
                        };
                        st.inodes.insert(
                            inode,
                            UnitServerInode {
                                attr,
                                children: HashMap::new(),
                                extents: Vec::new(),
                            },
                        );
                        st.inodes
                            .get_mut(&parent)
                            .unwrap()
                            .children
                            .insert(name, inode);
                        applied += 1;
                    }
                    Ok(VolumeResponse::PublishDirBatch { applied })
                }
                other => Err(VolumeClientError::Unsupported(format!(
                    "unexpected request in unit test: {other:?}"
                ))),
            }
        }

        fn drain_recalls(&self) -> Result<Vec<RecallNotice>, VolumeClientError> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn recall_during_create_does_not_resurrect_the_unpublished_cache_entry() {
        let transport = UnitMockTransport::new();
        let mount = |id| {
            Arc::new(
                SharedVolumeMount::mount(
                    MountConfig::new(501, JobId::new(1, id), PlacementEpoch(1)),
                    transport.clone(),
                    StubBlobs,
                    StubBlobs,
                )
                .unwrap(),
            )
        };
        let writer = mount(1);
        let other = mount(2);
        let epoch = writer.acquire_dir_lease(ROOT_INODE).unwrap();
        use std::sync::mpsc;
        use std::time::Duration;

        let (paused, at_cache) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        *writer.before_cache_insert.lock().unwrap() = Some(Box::new(move || {
            paused.send(()).unwrap();
            resume.recv().unwrap();
        }));
        let creator = writer.clone();
        let create = std::thread::spawn(move || {
            creator
                .symlink(ROOT_INODE, "link", b"s", 0o777, 0, 0)
                .unwrap()
        });
        at_cache.recv_timeout(Duration::from_secs(5)).unwrap();
        let recalling = writer.clone();
        let (started, starting) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let recall = std::thread::spawn(move || {
            started.send(()).unwrap();
            recalling.handle_dir_recall(ROOT_INODE, epoch).unwrap();
            done.send(()).unwrap();
            other.unlink(ROOT_INODE, "link", false).unwrap();
        });
        starting.recv_timeout(Duration::from_secs(5)).unwrap();
        let blocked = finished.recv_timeout(Duration::from_millis(200));
        release.send(()).unwrap();
        let link = create.join().unwrap();
        recall.join().unwrap();
        assert_eq!(blocked, Err(mpsc::RecvTimeoutError::Timeout));
        finished.try_recv().unwrap();
        assert!(matches!(
            writer.getattr(link.inode),
            Err(VolumeClientError::NotFound(_))
        ));
    }

    struct UnitBlobs {
        next_id: AtomicU64,
        blobs: Mutex<HashMap<BlobId, Vec<u8>>>,
    }

    impl UnitBlobs {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                next_id: AtomicU64::new(1),
                blobs: Mutex::new(HashMap::new()),
            })
        }
    }

    impl BlobUploader for UnitBlobs {
        fn upload_extent_data(
            &self,
            bytes: &[u8],
        ) -> Result<(BlobId, u32, u32), VolumeClientError> {
            use rvisor_protocol::{BlobClass, BlobTag, HashAlgorithm};
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let mut digest = [0u8; 32];
            digest[0..8].copy_from_slice(&id.to_le_bytes());
            let blob_id = BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
                digest,
            );
            self.blobs.lock().unwrap().insert(blob_id, bytes.to_vec());
            Ok((blob_id, 0, bytes.len() as u32))
        }

        fn sync_durable(&self) -> Result<(), VolumeClientError> {
            Ok(())
        }
    }

    impl BlobReader for UnitBlobs {
        fn read_extent(
            &self,
            blob: &BlobId,
            offset: u32,
            len: u32,
        ) -> Result<Vec<u8>, VolumeClientError> {
            let guard = self.blobs.lock().unwrap();
            let Some(data) = guard.get(blob) else {
                return Ok(Vec::new());
            };
            let start = (offset as usize).min(data.len());
            let end = start.saturating_add(len as usize).min(data.len());
            Ok(data[start..end].to_vec())
        }
    }

    type UnitMount = SharedVolumeMount<Arc<UnitMockTransport>, Arc<UnitBlobs>, Arc<UnitBlobs>>;

    struct UnitBackingFixture {
        transport: Arc<UnitMockTransport>,
        mount: Arc<UnitMount>,
        state: Arc<VolumeFsState>,
        backing: VolumeFsBacking,
        quiescence: Arc<QuiescenceDomain>,
        fs: Arc<Filesystem>,
    }

    fn make_unit_backing() -> UnitBackingFixture {
        ensure_unit_host();
        let transport = UnitMockTransport::new();
        let blobs = UnitBlobs::new();
        let mount = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(500, JobId::new(1, 500), PlacementEpoch(1)),
                Arc::clone(&transport),
                Arc::clone(&blobs),
                blobs,
            )
            .unwrap(),
        );
        let registry = VolumeFsRegistry::new();
        let state = Arc::new(VolumeFsState::new(
            1,
            VolumeFsConfig::compact(),
            Arc::clone(&mount) as Arc<dyn VolumeMountOps>,
        ));
        registry.register_mount(Arc::clone(&state));
        let backing = VolumeFsBacking {
            state: Arc::clone(&state),
            registry,
        };
        let quiescence = QuiescenceDomain::new();
        let fs = {
            let init_thread = quiescence.register();
            Filesystem::new(
                Arc::clone(&quiescence),
                &init_thread,
                FilesystemConfig::compact("test"),
                None,
            )
            .unwrap()
        };
        UnitBackingFixture {
            transport,
            mount,
            state,
            backing,
            quiescence,
            fs,
        }
    }

    fn commit_lookup(
        backing: &VolumeFsBacking,
        thread: &RegisteredThread,
        fs: &Filesystem,
        looked: &BackingEntry,
    ) -> Handle<Inode> {
        let handle = alloc_inode_for_entry(fs, thread, looked);
        {
            let pin = thread.pin();
            assert!(
                backing
                    .register_or_get_inode(&pin, fs, looked.ino, handle)
                    .is_none()
            );
        }
        backing.on_lookup_complete(thread, looked.ino, looked.file_kind);
        backing.on_inode_materialized(looked.ino, handle);
        handle
    }

    fn create_live_regular(
        backing: &VolumeFsBacking,
        thread: &RegisteredThread,
        name: &[u8],
        handle: Handle<Inode>,
    ) -> BackingEntry {
        let (spec, _) = backing
            .prepare_regular_file(thread, 0o644)
            .unwrap()
            .unwrap();
        let entry = backing
            .create_entry_in_backing(thread, ROOT_INODE, name, &spec)
            .unwrap()
            .unwrap();
        backing.on_entry_created(
            ROOT_INODE,
            name,
            entry.ino,
            handle,
            entry.mode,
            entry.backend_id,
        );
        entry
    }

    fn assert_no_bookkeeping_for(
        state: &VolumeFsState,
        vfs_ino: u64,
        vol_ino: InodeId,
        backend_id: u64,
    ) {
        let guard = state.table.read().unwrap();
        assert!(
            !guard.entry_meta.contains_key(&vfs_ino),
            "entry_meta leaked vfs_ino={vfs_ino}: {:?}",
            guard.entry_meta.get(&vfs_ino)
        );
        assert!(
            !guard.entry_meta.contains_key(&vol_ino),
            "entry_meta leaked vol_ino={vol_ino}: {:?}",
            guard.entry_meta.get(&vol_ino)
        );
        assert!(
            !guard.vfs_to_vol.contains_key(&vfs_ino),
            "vfs_to_vol leaked vfs_ino={vfs_ino}"
        );
        assert!(
            !guard.vfs_to_vol.contains_key(&vol_ino),
            "vfs_to_vol leaked vol_ino={vol_ino}"
        );
        assert!(
            !guard.vol_to_vfs.contains_key(&vol_ino),
            "vol_to_vfs leaked vol_ino={vol_ino}: {:?}",
            guard.vol_to_vfs.get(&vol_ino)
        );
        assert!(
            !guard.live_vol_inodes.contains_key(&vol_ino),
            "live_vol_inodes leaked vol_ino={vol_ino}: {:?}",
            guard.live_vol_inodes.get(&vol_ino)
        );
        if backend_id != 0 {
            assert!(
                !guard.backend_to_vol.contains_key(&backend_id),
                "backend_to_vol leaked backend_id={backend_id}"
            );
        }
        assert!(
            !guard.vol_to_backend.contains_key(&vol_ino),
            "vol_to_backend leaked vol_ino={vol_ino}"
        );
        assert!(
            !guard.pending_lookups.contains_key(&vfs_ino),
            "pending_lookups leaked vfs_ino={vfs_ino}: {:?}",
            guard.pending_lookups.get(&vfs_ino)
        );
        assert!(
            !guard.pending_lookups.contains_key(&vol_ino),
            "pending_lookups leaked vol_ino={vol_ino}: {:?}",
            guard.pending_lookups.get(&vol_ino)
        );
    }

    #[test]
    fn discarded_lookup_during_rename_keeps_live_owner_and_frees_cleanly() {
        let UnitBackingFixture {
            state,
            backing,
            quiescence,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let h1 = Handle::<Inode>::from_raw_parts(1, 1);

        let entry = create_live_regular(&backing, &thread, b"old.txt", h1);
        backing
            .rename_entry_in_backing(&thread, ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", 0)
            .unwrap();

        // Discarded cold lookup for `new.txt` while `entry_meta` still records `old.txt`:
        // no `on_inode_materialized` follows.
        let (looked_up, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"new.txt")
            .unwrap()
            .expect("moved entry visible under new name");
        assert_eq!(looked_up.ino, entry.ino);
        backing.on_lookup_complete(&thread, looked_up.ino, looked_up.file_kind);
        {
            let guard = state.table.read().unwrap();
            let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
            assert_eq!(meta.inode, Some(h1));
            assert_eq!(meta.name, "old.txt");
            assert!(guard.pending_lookups.is_empty());
        }

        backing.on_entry_renamed(
            ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", entry.ino, None, false,
        );
        {
            let guard = state.table.read().unwrap();
            let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
            assert_eq!(meta.inode, Some(h1));
            assert_eq!(meta.name, "new.txt");
        }

        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h1,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
    }

    #[test]
    fn discarded_lookup_on_dir_lease_file_before_and_after_batch_flush() {
        let UnitBackingFixture {
            transport,
            mount,
            state,
            backing,
            quiescence,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();

        mount.acquire_dir_lease(ROOT_INODE).unwrap();

        // Subcase A: before batch flush (still unpublished, zero PublishDirBatch RPCs).
        // Writing updates the file's effective_attr in the dir-lease local overlay, so a
        // discarded lookup of the same name sees changed attributes with zero RPCs.
        let h1 = Handle::<Inode>::from_raw_parts(1, 1);
        let entry_a = create_live_regular(&backing, &thread, b"local_a.txt", h1);
        assert!(
            entry_a.ino < LOCAL_INO_BASE,
            "create_entry_in_backing uses the dir-lease reserved volume inode number"
        );
        assert!(mount.is_unpublished_dir_file(entry_a.ino));
        assert_eq!(transport.publish_dir_batch_calls(), 0);

        let oh = mount
            .open(
                entry_a.ino,
                VolOpenFlags {
                    read: true,
                    write: true,
                    truncate: false,
                    append: false,
                    requested_lease: None,
                },
            )
            .unwrap();
        mount.write(oh, 0, b"unpublished-bytes").unwrap();
        mount.close(oh).unwrap();
        assert_eq!(transport.publish_dir_batch_calls(), 0);

        let (looked_a, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"local_a.txt")
            .unwrap()
            .expect("unpublished dir-lease file found locally");
        assert_eq!(looked_a.ino, entry_a.ino);
        assert_eq!(looked_a.size, 17);
        assert_eq!(transport.publish_dir_batch_calls(), 0);
        backing.on_lookup_complete(&thread, looked_a.ino, looked_a.file_kind);

        backing.on_inode_free_with_thread(
            &thread,
            entry_a.ino,
            h1,
            VOLUME_FILE_KIND,
            entry_a.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry_a.ino, entry_a.ino, entry_a.backend_id);

        // Subcase B: created under dir lease, still unpublished when rename begins
        // (`mount.rename` flushes the batch before issuing Rename), then discarded lookup.
        let h2 = Handle::<Inode>::from_raw_parts(2, 1);
        let entry_b = create_live_regular(&backing, &thread, b"local_b.txt", h2);
        assert!(mount.is_unpublished_dir_file(entry_b.ino));

        backing
            .rename_entry_in_backing(
                &thread,
                ROOT_INODE,
                b"local_b.txt",
                ROOT_INODE,
                b"local_b_new.txt",
                0,
            )
            .unwrap();
        let (looked_b, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"local_b_new.txt")
            .unwrap()
            .expect("renamed dir-lease file found");
        assert_eq!(looked_b.ino, entry_b.ino);
        backing.on_lookup_complete(&thread, looked_b.ino, looked_b.file_kind);

        backing.on_entry_renamed(
            ROOT_INODE,
            b"local_b.txt",
            ROOT_INODE,
            b"local_b_new.txt",
            entry_b.ino,
            None,
            false,
        );
        backing.on_inode_free_with_thread(
            &thread,
            entry_b.ino,
            h2,
            VOLUME_FILE_KIND,
            entry_b.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry_b.ino, entry_b.ino, entry_b.backend_id);

        // Subcase C: created under dir lease, explicitly flushed first, then rename +
        // discarded lookup.
        let h3 = Handle::<Inode>::from_raw_parts(3, 1);
        let entry_c = create_live_regular(&backing, &thread, b"local_c.txt", h3);
        assert!(mount.is_unpublished_dir_file(entry_c.ino));
        mount.flush_dir_batch(ROOT_INODE).unwrap();
        assert!(!mount.is_unpublished_dir_file(entry_c.ino));

        backing
            .rename_entry_in_backing(
                &thread,
                ROOT_INODE,
                b"local_c.txt",
                ROOT_INODE,
                b"local_c_new.txt",
                0,
            )
            .unwrap();
        let (looked_c, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"local_c_new.txt")
            .unwrap()
            .expect("flushed dir-lease file found under new name");
        assert_eq!(looked_c.ino, entry_c.ino);
        backing.on_lookup_complete(&thread, looked_c.ino, looked_c.file_kind);

        backing.on_entry_renamed(
            ROOT_INODE,
            b"local_c.txt",
            ROOT_INODE,
            b"local_c_new.txt",
            entry_c.ino,
            None,
            false,
        );
        backing.on_inode_free_with_thread(
            &thread,
            entry_c.ino,
            h3,
            VOLUME_FILE_KIND,
            entry_c.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry_c.ino, entry_c.ino, entry_c.backend_id);
    }

    #[test]
    fn on_entry_renamed_recovers_live_owner_when_record_cleared_by_evicted_race_inode() {
        let UnitBackingFixture {
            state,
            backing,
            quiescence,
            fs,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let h1 = Handle::<Inode>::from_raw_parts(100, 1);

        let entry = create_live_regular(&backing, &thread, b"old.txt", h1);
        backing
            .rename_entry_in_backing(&thread, ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", 0)
            .unwrap();

        // A racing lookup materializes a second inode `h2` for the moved volume inode and
        // is evicted before `on_entry_renamed` runs, removing `entry_meta[ino]` while `h1`
        // remains the sole registered handle in `live_vol_inodes`.
        let (looked, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"new.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked.ino, entry.ino);
        let h2 = commit_lookup(&backing, &thread, &fs, &looked);
        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h2,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        assert!(
            !state
                .table
                .read()
                .unwrap()
                .entry_meta
                .contains_key(&entry.ino)
        );

        backing.on_entry_renamed(
            ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", entry.ino, None, false,
        );
        assert_eq!(
            state
                .table
                .read()
                .unwrap()
                .entry_meta
                .get(&entry.ino)
                .and_then(|m| m.inode),
            Some(h1)
        );

        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h1,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
    }

    #[test]
    fn lookup_after_revalidate_purge_hands_owner_to_new_inode_and_old_free_preserves_it() {
        let UnitBackingFixture {
            transport,
            state,
            backing,
            quiescence,
            fs,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let h_old = Handle::<Inode>::from_raw_parts(100, 1);

        let entry = create_live_regular(&backing, &thread, b"reval.txt", h_old);

        // Simulate another mount modifying the same volume inode in place.
        transport.mutate_attr(entry.ino, |a| {
            a.size = 64;
            a.mtime_unix_ms += 10;
        });
        assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

        // Kernel purges the dentry while `h_old` is still held open, then re-looks up
        // and materializes `h_new`.
        let (looked, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"reval.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked.ino, entry.ino);
        assert_eq!(looked.size, 64);
        let h_new = commit_lookup(&backing, &thread, &fs, &looked);
        assert_eq!(
            state
                .table
                .read()
                .unwrap()
                .entry_meta
                .get(&entry.ino)
                .and_then(|m| m.inode),
            Some(h_new)
        );

        // Freeing the purged `h_old` must not disturb `h_new`'s record or backend maps.
        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h_old,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        {
            let guard = state.table.read().unwrap();
            let meta = guard
                .entry_meta
                .get(&entry.ino)
                .expect("new owner record preserved");
            assert_eq!(meta.inode, Some(h_new));
            assert_eq!(meta.attr.size, 64);
            assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
            assert_eq!(
                guard.backend_to_vol.get(&entry.backend_id),
                Some(&entry.ino)
            );
            assert_eq!(
                guard.vol_to_backend.get(&entry.ino),
                Some(&entry.backend_id)
            );
        }
        assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

        // Freeing `h_new` cleans everything up.
        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h_new,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
    }

    #[test]
    fn lookup_of_unchanged_entry_keeps_owner() {
        let UnitBackingFixture {
            state,
            backing,
            quiescence,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let h1 = Handle::<Inode>::from_raw_parts(1, 1);

        let entry = create_live_regular(&backing, &thread, b"same.txt", h1);
        let (looked, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"same.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked.ino, entry.ino);
        backing.on_lookup_complete(&thread, looked.ino, looked.file_kind);
        assert_eq!(
            state
                .table
                .read()
                .unwrap()
                .entry_meta
                .get(&entry.ino)
                .and_then(|m| m.inode),
            Some(h1)
        );

        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h1,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
    }

    #[test]
    fn lookup_after_remote_attr_change_refreshes_attrs_and_keeps_owner() {
        let UnitBackingFixture {
            transport,
            state,
            backing,
            quiescence,
            fs,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let h1 = Handle::<Inode>::from_raw_parts(100, 1);

        let entry = create_live_regular(&backing, &thread, b"remote.txt", h1);
        transport.mutate_attr(entry.ino, |a| {
            a.size = 42;
            a.mode = 0o600;
            a.mtime_unix_ms += 25;
        });

        // Discarded lookup (no `register_or_get_inode`) after another mount changed attrs
        // must leave the live `entry_meta` record untouched so `revalidate` still sees the
        // remote change and triggers a refresh on the next walk.
        let (looked, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"remote.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked.ino, entry.ino);
        assert_eq!(looked.size, 42);
        backing.on_lookup_complete(&thread, looked.ino, looked.file_kind);
        {
            let guard = state.table.read().unwrap();
            let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
            assert_eq!(meta.inode, Some(h1));
            assert_eq!(meta.attr.size, 0);
            assert_eq!(meta.attr.mode, 0o644);
            assert!(guard.pending_lookups.is_empty());
        }
        assert!(
            backing.revalidate(&thread, entry.ino) == Revalidated::Stale,
            "revalidate must still return false after a discarded lookup with changed attrs"
        );

        // Next walk accepts the lookup and refreshes `entry_meta` under `h2`.
        let (looked2, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"remote.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked2.size, 42);
        let h2 = commit_lookup(&backing, &thread, &fs, &looked2);
        {
            let guard = state.table.read().unwrap();
            let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
            assert_eq!(meta.inode, Some(h2));
            assert_eq!(meta.attr.size, 42);
            assert_eq!(meta.attr.mode, 0o600);
            assert!(guard.pending_lookups.is_empty());
        }
        assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h1,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h2,
            VOLUME_FILE_KIND,
            looked2.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, looked2.backend_id);
    }

    fn create_live_dir(
        backing: &VolumeFsBacking,
        thread: &RegisteredThread,
        name: &[u8],
        handle: Handle<Inode>,
    ) -> BackingEntry {
        let spec = CreateInodeSpec {
            mode: S_IFDIR | 0o755,
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FsFileKind::DIRECTORY,
            backend_id: 0,
            size: 0,
            symlink_target: None,
            evictable: Some(true),
            explicit_ino: None,
            content: Handle::INVALID,
        };
        let entry = backing
            .create_entry_in_backing(thread, ROOT_INODE, name, &spec)
            .unwrap()
            .unwrap();
        backing.on_entry_created(ROOT_INODE, name, entry.ino, handle, entry.mode, 0);
        entry
    }

    #[test]
    fn lookup_after_revalidate_purge_survives_old_free_before_materialized_for_regular_file() {
        let UnitBackingFixture {
            transport,
            state,
            backing,
            quiescence,
            fs,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let h_old = Handle::<Inode>::from_raw_parts(100, 1);

        let entry = create_live_regular(&backing, &thread, b"reval_reg.txt", h_old);

        transport.mutate_attr(entry.ino, |a| {
            a.size = 64;
            a.mtime_unix_ms += 10;
        });
        assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

        // Kernel purges the stale dentry (`h_old` stays pinned), performs the backing
        // lookup, then `h_old`'s last pin drops BEFORE `register_or_get_inode(h_new)`.
        let (looked, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"reval_reg.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked.ino, entry.ino);
        assert_eq!(looked.size, 64);

        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h_old,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );

        let h_new = commit_lookup(&backing, &thread, &fs, &looked);

        {
            let guard = state.table.read().unwrap();
            let meta = guard
                .entry_meta
                .get(&entry.ino)
                .expect("entry_meta must exist for newly materialized regular file");
            assert_eq!(meta.inode, Some(h_new));
            assert_eq!(meta.vol_ino, entry.ino);
            assert_eq!(meta.attr.size, 64);
            assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
            assert_eq!(guard.vol_to_vfs.get(&entry.ino), Some(&vec![entry.ino]));
            let live = guard
                .live_vol_inodes
                .get(&entry.ino)
                .expect("live_vol_inodes must contain h_new");
            assert_eq!(live.len(), 1);
            assert!(live.contains_key(&h_new));
            assert_eq!(
                guard.backend_to_vol.get(&looked.backend_id),
                Some(&entry.ino),
                "backend_to_vol must resolve h_new's backend_id"
            );
            assert_eq!(
                guard.vol_to_backend.get(&entry.ino),
                Some(&looked.backend_id),
                "vol_to_backend must map vol_ino to h_new's backend_id"
            );
        }
        assert_eq!(state.resolve_backend_id(looked.backend_id), Some(entry.ino));
        assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h_new,
            VOLUME_FILE_KIND,
            looked.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, looked.backend_id);
    }

    #[test]
    fn revalidate_does_not_answer_fresh_over_a_record_changed_while_its_lookup_was_out() {
        let UnitBackingFixture {
            transport,
            state,
            backing,
            quiescence,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let entry = create_live_dir(
            &backing,
            &thread,
            b"d",
            Handle::<Inode>::from_raw_parts(100, 1),
        );
        let ino = entry.ino;
        let record = |state: &VolumeFsState| {
            let guard = state.table.read().unwrap();
            guard.entry_meta.get(&ino).unwrap().attr.clone()
        };

        // Another mount changed the directory, so the lookup's answer differs from the record;
        // while that answer is on its way, this mount's own `chmod 700` completes.
        transport.mutate_attr(ino, |a| a.mtime_unix_ms += 10);
        let (server, mount_state) = (Arc::clone(&transport), Arc::clone(&state));
        transport.after_next_lookup(move || {
            let mut chmodded = None;
            server.mutate_attr(ino, |a| {
                a.mode = 0o700;
                a.mtime_unix_ms += 1;
                chmodded = Some(a.clone());
            });
            mount_state.update_cached_attr_for_vol_ino(ino, &chmodded.unwrap());
        });
        assert_eq!(backing.revalidate(&thread, ino), Revalidated::Valid);
        assert_eq!(record(&state).mode, 0o700);
        assert_eq!(backing.revalidate(&thread, ino), Revalidated::Valid);

        // Removed while the lookup was out: there is nothing left to keep.
        transport.mutate_attr(ino, |a| a.mtime_unix_ms += 10);
        let mount_state = Arc::clone(&state);
        transport.after_next_lookup(move || {
            mount_state.table.write().unwrap().entry_meta.remove(&ino);
        });
        assert_eq!(backing.revalidate(&thread, ino), Revalidated::Stale);
    }

    #[test]
    fn lookup_after_revalidate_purge_survives_old_free_before_materialized_for_directory() {
        let UnitBackingFixture {
            transport,
            state,
            backing,
            quiescence,
            fs,
            ..
        } = make_unit_backing();
        let thread = quiescence.register();
        let h_old = Handle::<Inode>::from_raw_parts(100, 1);

        let entry = create_live_dir(&backing, &thread, b"reval_dir", h_old);

        // An attribute change does not make a directory stale: the kernel gets the new values.
        transport.mutate_attr(entry.ino, |a| {
            a.mtime_unix_ms += 10;
            a.nlink += 1;
            a.mode = 0o700;
        });
        let Revalidated::Fresh(attrs) = backing.revalidate(&thread, entry.ino) else {
            panic!("a directory whose attributes changed must come back fresh");
        };
        assert_eq!((attrs.mode, attrs.nlink), (0o700, 3));
        assert_eq!(attrs.mtime_ns, attrs.ctime_ns);
        assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Valid);
        // A lookup that fails does.
        transport.fail_next_lookup_of(entry.ino);
        assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

        let (looked, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"reval_dir")
            .unwrap()
            .unwrap();
        assert_eq!(looked.ino, entry.ino);
        assert_eq!(looked.backend_id, 0);

        backing.on_inode_free_with_thread(&thread, entry.ino, h_old, FsFileKind::DIRECTORY, 0, 2);

        let h_new = commit_lookup(&backing, &thread, &fs, &looked);

        {
            let guard = state.table.read().unwrap();
            let meta = guard
                .entry_meta
                .get(&entry.ino)
                .expect("entry_meta must exist for newly materialized directory");
            assert_eq!(meta.inode, Some(h_new));
            assert_eq!(meta.vol_ino, entry.ino);
            assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
            assert_eq!(guard.vol_to_vfs.get(&entry.ino), Some(&vec![entry.ino]));
            let live = guard
                .live_vol_inodes
                .get(&entry.ino)
                .expect("live_vol_inodes must contain h_new");
            assert_eq!(live.len(), 1);
            assert!(live.contains_key(&h_new));
        }
        assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

        backing.on_inode_free_with_thread(&thread, entry.ino, h_new, FsFileKind::DIRECTORY, 0, 2);
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, 0);
    }

    struct UnitLatch {
        ready: Mutex<bool>,
        cv: std::sync::Condvar,
    }

    impl UnitLatch {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                ready: Mutex::new(false),
                cv: std::sync::Condvar::new(),
            })
        }

        fn signal(&self) {
            let mut g = self.ready.lock().unwrap_or_else(|e| e.into_inner());
            *g = true;
            self.cv.notify_all();
        }

        fn wait(&self, what: &str) {
            let timeout = std::time::Duration::from_secs(10);
            let deadline = std::time::Instant::now() + timeout;
            let mut g = self.ready.lock().unwrap_or_else(|e| e.into_inner());
            while !*g {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    panic!("timed out after {timeout:?} waiting for {what}");
                }
                let (guard, res) = self
                    .cv
                    .wait_timeout(g, rem)
                    .unwrap_or_else(|e| e.into_inner());
                g = guard;
                if res.timed_out() && !*g {
                    panic!("timed out after {timeout:?} waiting for {what}");
                }
            }
        }
    }

    struct UnitThreadGuard<T, F: FnOnce()> {
        handle: Option<std::thread::JoinHandle<T>>,
        on_drop: Option<F>,
    }

    impl<T, F: FnOnce()> UnitThreadGuard<T, F> {
        fn new(handle: std::thread::JoinHandle<T>, on_drop: F) -> Self {
            Self {
                handle: Some(handle),
                on_drop: Some(on_drop),
            }
        }

        fn join(mut self) -> T {
            if let Some(f) = self.on_drop.take() {
                f();
            }
            self.handle
                .take()
                .expect("thread handle present")
                .join()
                .expect("worker thread must not panic")
        }
    }

    impl<T, F: FnOnce()> Drop for UnitThreadGuard<T, F> {
        fn drop(&mut self) {
            if let Some(f) = self.on_drop.take() {
                f();
            }
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    struct UnitVfsMount {
        domain: Arc<QuiescenceDomain>,
        vfs: Arc<Vfs>,
        _root_mem: rvisor_kernel_fs::MemFs,
        ctx: Handle<FsContext>,
        fds: Arc<rvisor_kernel_fs::FdTable>,
        handle: VolumeFsHandle,
    }

    fn make_unit_vfs_mount(
        transport: Arc<UnitMockTransport>,
        blobs: Arc<UnitBlobs>,
        job_id: JobId,
    ) -> UnitVfsMount {
        ensure_unit_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            rvisor_kernel_fs::MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store()))
                .unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = rvisor_kernel_fs::FdTable::with_default_limit();
        vfs.mkdir(&thread, ctx, b"/vol", 0o755).unwrap();
        let mount = Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(501, job_id, PlacementEpoch(1)),
                transport,
                Arc::clone(&blobs),
                blobs,
            )
            .unwrap(),
        );
        let handle = VolumeFs::mount_shared_at(
            &vfs,
            &thread,
            ctx,
            b"/vol",
            mount,
            MountFlags::EMPTY,
            VolumeFsConfig::compact(),
            VolumeFsRegistry::new(),
        )
        .unwrap();
        UnitVfsMount {
            domain,
            vfs,
            _root_mem: root_mem,
            ctx,
            fds,
            handle,
        }
    }

    #[derive(Clone, Copy)]
    enum RevalidateFreeWindow {
        /// Free `h_old` after `lookup_with_thread` and before `register_or_get_inode` commits.
        BeforeCommit,
        /// Free `h_old` after `register_or_get_inode` commits and before `on_inode_materialized`.
        AfterCommitBeforeMaterialized,
    }

    fn run_threaded_revalidate_purge_regular_file(window: RevalidateFreeWindow, job_base: u64) {
        let transport = UnitMockTransport::new();
        let blobs = UnitBlobs::new();
        let sb_a = make_unit_vfs_mount(
            Arc::clone(&transport),
            Arc::clone(&blobs),
            JobId::new(1, job_base),
        );
        let sb_b = make_unit_vfs_mount(
            Arc::clone(&transport),
            Arc::clone(&blobs),
            JobId::new(1, job_base + 1),
        );
        let thread_a = sb_a.domain.register();
        let thread_b = sb_b.domain.register();

        // Create `/vol/file.txt` on mount A and keep an open FD pinning `h_old`.
        let fd_old = sb_a
            .vfs
            .open(
                &thread_a,
                sb_a.ctx,
                &sb_a.fds,
                b"/vol/file.txt",
                FsOpenFlags::CREAT | FsOpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        assert_eq!(
            sb_a.vfs.write(&thread_a, &sb_a.fds, fd_old, b"v1").unwrap(),
            2
        );
        let st_old = sb_a.vfs.fstat(&thread_a, &sb_a.fds, fd_old).unwrap();
        let ino = st_old.ino;
        sb_a.handle.sync_file(ino).unwrap();

        // Mount B modifies `/vol/file.txt` in place (bumping size & mtime).
        let updated = b"v2-updated-payload";
        let fd_b = sb_b
            .vfs
            .open(
                &thread_b,
                sb_b.ctx,
                &sb_b.fds,
                b"/vol/file.txt",
                FsOpenFlags::RDWR | FsOpenFlags::TRUNC,
                0,
            )
            .unwrap();
        assert_eq!(
            sb_b.vfs.write(&thread_b, &sb_b.fds, fd_b, updated).unwrap(),
            updated.len()
        );
        sb_b.vfs.close(&thread_b, &sb_b.fds, fd_b).unwrap();

        let hit_between = UnitLatch::new();
        let release_walker = UnitLatch::new();
        let fired = Arc::new(AtomicBool::new(false));
        let hook_slot = match window {
            RevalidateFreeWindow::BeforeCommit => &sb_a.handle.volume_fs().state.after_lookup_hook,
            RevalidateFreeWindow::AfterCommitBeforeMaterialized => {
                &sb_a.handle.volume_fs().state.on_lookup_complete_hook
            }
        };
        {
            let hit = Arc::clone(&hit_between);
            let rel = Arc::clone(&release_walker);
            let fired = Arc::clone(&fired);
            *hook_slot.lock().unwrap() = Some(Arc::new(move |looked_ino| {
                if looked_ino == ino && !fired.swap(true, Ordering::AcqRel) {
                    hit.signal();
                    rel.wait("main thread to drop fd_old in revalidate window");
                }
            }));
        }

        let domain_w = Arc::clone(&sb_a.domain);
        let vfs_w = Arc::clone(&sb_a.vfs);
        let ctx_w = sb_a.ctx;
        let walker = UnitThreadGuard::new(
            std::thread::spawn(move || {
                let t = domain_w.register();
                vfs_w.stat(&t, ctx_w, b"/vol/file.txt")
            }),
            {
                let rel = Arc::clone(&release_walker);
                move || rel.signal()
            },
        );

        hit_between.wait("walker to reach revalidate hook");
        sb_a.vfs.close(&thread_a, &sb_a.fds, fd_old).unwrap();
        let st_new = walker.join().expect("walker stat must succeed");
        *hook_slot.lock().unwrap() = None;
        assert_eq!(st_new.ino, ino);
        assert_eq!(st_new.size, updated.len() as u64);

        // Verify all tables hold `h_new` and `open` + `read` on `h_new` resolve cleanly.
        {
            let guard = sb_a.handle.volume_fs().state.table.read().unwrap();
            let meta = guard
                .entry_meta
                .get(&ino)
                .expect("entry_meta must hold newly materialized h_new");
            assert!(meta.inode.is_some());
            assert_eq!(meta.attr.size, updated.len() as u64);
            assert_eq!(guard.vfs_to_vol.get(&ino), Some(&ino));
            assert_eq!(guard.vol_to_vfs.get(&ino), Some(&vec![ino]));
            assert_eq!(guard.live_vol_inodes.get(&ino).map(HashMap::len), Some(1));
            let bid = *guard
                .vol_to_backend
                .get(&ino)
                .expect("vol_to_backend must remain populated for h_new");
            assert_eq!(guard.backend_to_vol.get(&bid), Some(&ino));
        }

        let rfd = sb_a
            .vfs
            .open(
                &thread_a,
                sb_a.ctx,
                &sb_a.fds,
                b"/vol/file.txt",
                FsOpenFlags::RDONLY,
                0,
            )
            .expect("open on newly materialized h_new must succeed (backend_to_vol intact)");
        let mut buf = vec![0u8; 64];
        let n = sb_a.vfs.read(&thread_a, &sb_a.fds, rfd, &mut buf).unwrap();
        assert_eq!(&buf[..n], updated);
        sb_a.vfs.close(&thread_a, &sb_a.fds, rfd).unwrap();

        sb_a.vfs
            .unlink(&thread_a, sb_a.ctx, b"/vol/file.txt")
            .unwrap();
        assert!(
            !sb_a.handle.volume_fs().debug_has_inode_bookkeeping(ino),
            "unlinking h_new must leave zero bookkeeping: {:?}",
            sb_a.handle.volume_fs().debug_table_counts()
        );
        assert_eq!(
            sb_a.handle.volume_fs().debug_table_counts(),
            (0, 1, 1, 0, 0, 0)
        );
        assert_eq!(sb_a.handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    fn run_threaded_revalidate_purge_symlink_in_dir(window: RevalidateFreeWindow, job_base: u64) {
        let transport = UnitMockTransport::new();
        let blobs = UnitBlobs::new();
        let sb_a = make_unit_vfs_mount(
            Arc::clone(&transport),
            Arc::clone(&blobs),
            JobId::new(1, job_base),
        );
        let sb_b = make_unit_vfs_mount(
            Arc::clone(&transport),
            Arc::clone(&blobs),
            JobId::new(1, job_base + 1),
        );
        let thread_a = sb_a.domain.register();
        let thread_b = sb_b.domain.register();

        // Create `/vol/dir` on mount A and hold an open dirfd pinning `h_old`.
        sb_a.vfs
            .mkdir(&thread_a, sb_a.ctx, b"/vol/dir", 0o755)
            .unwrap();
        let dir_fd = sb_a
            .vfs
            .open(
                &thread_a,
                sb_a.ctx,
                &sb_a.fds,
                b"/vol/dir",
                FsOpenFlags::RDONLY | FsOpenFlags::DIRECTORY,
                0,
            )
            .unwrap();
        let dir_ino = sb_a.vfs.fstat(&thread_a, &sb_a.fds, dir_fd).unwrap().ino;

        // Mount B creates a file under `/vol/dir`, and mount A's next lookup of the directory
        // fails once; the failed lookup is what makes mount A's cached `/vol/dir` stale.
        let rfd = sb_b
            .vfs
            .open(
                &thread_b,
                sb_b.ctx,
                &sb_b.fds,
                b"/vol/dir/remote.txt",
                FsOpenFlags::CREAT | FsOpenFlags::RDWR,
                0o644,
            )
            .unwrap();
        sb_b.vfs.close(&thread_b, &sb_b.fds, rfd).unwrap();
        transport.fail_next_lookup_of(dir_ino);

        let hit_between = UnitLatch::new();
        let release_walker = UnitLatch::new();
        let fired = Arc::new(AtomicBool::new(false));
        let hook_slot = match window {
            RevalidateFreeWindow::BeforeCommit => &sb_a.handle.volume_fs().state.after_lookup_hook,
            RevalidateFreeWindow::AfterCommitBeforeMaterialized => {
                &sb_a.handle.volume_fs().state.on_lookup_complete_hook
            }
        };
        {
            let hit = Arc::clone(&hit_between);
            let rel = Arc::clone(&release_walker);
            let fired = Arc::clone(&fired);
            *hook_slot.lock().unwrap() = Some(Arc::new(move |looked_ino| {
                if looked_ino == dir_ino && !fired.swap(true, Ordering::AcqRel) {
                    hit.signal();
                    rel.wait("main thread to close dir_fd in revalidate window");
                }
            }));
        }

        let domain_w = Arc::clone(&sb_a.domain);
        let vfs_w = Arc::clone(&sb_a.vfs);
        let ctx_w = sb_a.ctx;
        let walker = UnitThreadGuard::new(
            std::thread::spawn(move || {
                let t = domain_w.register();
                vfs_w.symlink(&t, ctx_w, b"target-val", b"/vol/dir/sym")
            }),
            {
                let rel = Arc::clone(&release_walker);
                move || rel.signal()
            },
        );

        hit_between.wait("walker to reach revalidate hook");
        sb_a.vfs.close(&thread_a, &sb_a.fds, dir_fd).unwrap();
        walker
            .join()
            .expect("symlink under re-materialized /vol/dir must succeed");
        *hook_slot.lock().unwrap() = None;

        // On the next lookup of `/vol/dir/sym`, `revalidate(dir_ino)` must return `true`
        // so `d_new` is NOT purged and the cached symlink survives.
        let sym_st = sb_a
            .vfs
            .lstat(&thread_a, sb_a.ctx, b"/vol/dir/sym")
            .expect("symlink under re-materialized directory must survive next lookup");
        assert_eq!(sym_st.mode & rvisor_kernel_fs::S_IFMT, S_IFLNK);
        assert_eq!(
            sb_a.vfs
                .readlink(&thread_a, sb_a.ctx, b"/vol/dir/sym")
                .unwrap(),
            b"target-val"
        );

        // Clean up and verify zero bookkeeping leaks.
        sb_a.vfs
            .unlink(&thread_a, sb_a.ctx, b"/vol/dir/sym")
            .unwrap();
        sb_a.vfs
            .unlink(&thread_a, sb_a.ctx, b"/vol/dir/remote.txt")
            .unwrap();
        sb_a.vfs.rmdir(&thread_a, sb_a.ctx, b"/vol/dir").unwrap();
        assert!(!sb_a.handle.volume_fs().debug_has_inode_bookkeeping(dir_ino));
        assert_eq!(
            sb_a.handle.volume_fs().debug_table_counts(),
            (0, 1, 1, 0, 0, 0)
        );
        assert_eq!(sb_a.handle.volume_fs().debug_pending_lookup_count(), 0);
    }

    #[test]
    fn threaded_revalidate_purge_old_free_before_materialized_preserves_regular_file_io_and_tables()
    {
        run_threaded_revalidate_purge_regular_file(RevalidateFreeWindow::BeforeCommit, 501);
    }

    #[test]
    fn threaded_revalidate_purge_old_free_before_materialized_preserves_symlink_in_dir() {
        run_threaded_revalidate_purge_symlink_in_dir(RevalidateFreeWindow::BeforeCommit, 503);
    }

    #[test]
    fn threaded_revalidate_purge_old_free_after_commit_before_materialized_preserves_regular_file_io_and_tables()
     {
        run_threaded_revalidate_purge_regular_file(
            RevalidateFreeWindow::AfterCommitBeforeMaterialized,
            505,
        );
    }

    #[test]
    fn threaded_revalidate_purge_old_free_after_commit_before_materialized_preserves_symlink_in_dir()
     {
        run_threaded_revalidate_purge_symlink_in_dir(
            RevalidateFreeWindow::AfterCommitBeforeMaterialized,
            507,
        );
    }

    #[test]
    fn pending_lookups_cleared_on_commit_discard_free_unlink_rename_replace_and_bounded() {
        let UnitBackingFixture {
            transport,
            mount,
            state,
            backing,
            quiescence,
            fs,
        } = make_unit_backing();
        let thread = quiescence.register();

        // 1. Accepted lookup: staged in `pending_lookups`, committed by
        //    `register_or_get_inode`, removed by `on_lookup_complete`, and
        //    `on_inode_materialized` leaves the committed owner intact.
        let attr_acc = mount.create(ROOT_INODE, "acc.txt", 0o644, 0, 0).unwrap();
        let (looked_acc, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"acc.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked_acc.ino, attr_acc.inode);
        let h_acc = alloc_inode_for_entry(&fs, &thread, &looked_acc);
        {
            let guard = state.table.read().unwrap();
            assert_eq!(guard.pending_lookups.len(), 1);
            assert!(
                !guard.entry_meta.contains_key(&attr_acc.inode),
                "lookup_with_thread must not write entry_meta before commit"
            );
            assert!(
                !guard.vfs_to_vol.contains_key(&attr_acc.inode),
                "lookup_with_thread must not write vfs_to_vol before commit"
            );
            assert!(
                !guard.backend_to_vol.contains_key(&looked_acc.backend_id),
                "lookup_with_thread must not write backend_to_vol before commit"
            );
            assert!(
                !guard.vol_to_backend.contains_key(&attr_acc.inode),
                "lookup_with_thread must not write vol_to_backend before commit"
            );
        }
        {
            let pin = thread.pin();
            assert!(
                backing
                    .register_or_get_inode(&pin, &fs, attr_acc.inode, h_acc)
                    .is_none()
            );
        }
        {
            let guard = state.table.read().unwrap();
            assert_eq!(
                guard.entry_meta.get(&attr_acc.inode).and_then(|m| m.inode),
                Some(h_acc),
                "register_or_get_inode must commit entry_meta before dentry insertion"
            );
            assert_eq!(
                guard.backend_to_vol.get(&looked_acc.backend_id),
                Some(&attr_acc.inode),
                "register_or_get_inode must commit backend_to_vol before dentry insertion"
            );
        }
        backing.on_lookup_complete(&thread, attr_acc.inode, looked_acc.file_kind);
        assert!(state.table.read().unwrap().pending_lookups.is_empty());
        backing.on_inode_materialized(attr_acc.inode, h_acc);
        backing.on_inode_free_with_thread(
            &thread,
            attr_acc.inode,
            h_acc,
            VOLUME_FILE_KIND,
            looked_acc.backend_id,
            1,
        );
        assert_no_bookkeeping_for(
            &state,
            attr_acc.inode,
            attr_acc.inode,
            looked_acc.backend_id,
        );

        // 2. Discarded lookups followed by `on_lookup_complete` and inode free (`nlink = 1`
        //    and `nlink = 0`).
        let h_disc1 = Handle::<Inode>::from_raw_parts(11, 1);
        let e_disc1 = create_live_regular(&backing, &thread, b"disc1.txt", h_disc1);
        let (l1, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"disc1.txt")
            .unwrap()
            .unwrap();
        assert_eq!(state.table.read().unwrap().pending_lookups.len(), 1);
        backing.on_lookup_complete(&thread, l1.ino, l1.file_kind);
        assert!(state.table.read().unwrap().pending_lookups.is_empty());
        backing.on_inode_free_with_thread(
            &thread,
            e_disc1.ino,
            h_disc1,
            VOLUME_FILE_KIND,
            e_disc1.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, e_disc1.ino, e_disc1.ino, e_disc1.backend_id);

        let h_disc2 = Handle::<Inode>::from_raw_parts(12, 1);
        let e_disc2 = create_live_regular(&backing, &thread, b"disc2.txt", h_disc2);
        let (l2, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"disc2.txt")
            .unwrap()
            .unwrap();
        assert_eq!(state.table.read().unwrap().pending_lookups.len(), 1);
        backing.on_inode_free_with_thread(
            &thread,
            e_disc2.ino,
            h_disc2,
            VOLUME_FILE_KIND,
            e_disc2.backend_id,
            0,
        );
        backing.on_lookup_complete(&thread, l2.ino, l2.file_kind);
        assert_no_bookkeeping_for(&state, e_disc2.ino, e_disc2.ino, e_disc2.backend_id);

        // 3. Discarded lookup concurrent with `on_entry_removed` (unlink) is cleared by
        //    `on_lookup_complete`.
        let h_un = Handle::<Inode>::from_raw_parts(13, 1);
        let e_un = create_live_regular(&backing, &thread, b"unlinked.txt", h_un);
        let (l_un, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"unlinked.txt")
            .unwrap()
            .unwrap();
        assert_eq!(state.table.read().unwrap().pending_lookups.len(), 1);
        backing.on_entry_removed(ROOT_INODE, b"unlinked.txt", e_un.ino, false);
        backing.on_lookup_complete(&thread, l_un.ino, l_un.file_kind);
        assert!(state.table.read().unwrap().pending_lookups.is_empty());
        backing.on_inode_free_with_thread(
            &thread,
            e_un.ino,
            h_un,
            VOLUME_FILE_KIND,
            e_un.backend_id,
            0,
        );
        assert_no_bookkeeping_for(&state, e_un.ino, e_un.ino, e_un.backend_id);

        // 4. Discarded lookup concurrent with `on_entry_renamed`'s replaced branch
        //    (rename-replace) is cleared by `on_lookup_complete`.
        let h_src = Handle::<Inode>::from_raw_parts(14, 1);
        let h_dst = Handle::<Inode>::from_raw_parts(15, 1);
        let e_src = create_live_regular(&backing, &thread, b"src_r.txt", h_src);
        let e_dst = create_live_regular(&backing, &thread, b"dst_r.txt", h_dst);
        let (l_dst, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"dst_r.txt")
            .unwrap()
            .unwrap();
        assert!(
            state
                .table
                .read()
                .unwrap()
                .pending_lookups
                .contains_key(&e_dst.ino)
        );
        backing
            .rename_entry_in_backing(
                &thread,
                ROOT_INODE,
                b"src_r.txt",
                ROOT_INODE,
                b"dst_r.txt",
                0,
            )
            .unwrap();
        backing.on_entry_renamed(
            ROOT_INODE,
            b"src_r.txt",
            ROOT_INODE,
            b"dst_r.txt",
            e_src.ino,
            Some(e_dst.ino),
            false,
        );
        backing.on_lookup_complete(&thread, l_dst.ino, l_dst.file_kind);
        assert!(
            !state
                .table
                .read()
                .unwrap()
                .pending_lookups
                .contains_key(&e_dst.ino)
        );
        backing.on_inode_free_with_thread(
            &thread,
            e_dst.ino,
            h_dst,
            VOLUME_FILE_KIND,
            e_dst.backend_id,
            0,
        );
        backing.on_inode_free_with_thread(
            &thread,
            e_src.ino,
            h_src,
            VOLUME_FILE_KIND,
            e_src.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, e_dst.ino, e_dst.ino, e_dst.backend_id);
        assert_no_bookkeeping_for(&state, e_src.ino, e_src.ino, e_src.backend_id);

        // 5. Discarded lookups for inodes with NO live handle and concurrent in-flight
        //    lookups on the same inode: `on_lookup_complete` decrements `in_flight` and
        //    removes at zero, leaving zero leaks and bounding the map by in-flight count.
        let attr_nolive = mount.create(ROOT_INODE, "nolive.txt", 0o644, 0, 0).unwrap();
        let (l_nl1, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"nolive.txt")
            .unwrap()
            .unwrap();
        let (l_nl2, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"nolive.txt")
            .unwrap()
            .unwrap();
        assert_ne!(l_nl1.backend_id, l_nl2.backend_id);
        assert_eq!(
            state
                .table
                .read()
                .unwrap()
                .pending_lookups
                .get(&attr_nolive.inode)
                .map(|p| p.in_flight),
            Some(2)
        );
        backing.on_lookup_complete(&thread, l_nl1.ino, l_nl1.file_kind);
        assert_eq!(
            state
                .table
                .read()
                .unwrap()
                .pending_lookups
                .get(&attr_nolive.inode)
                .map(|p| p.in_flight),
            Some(1)
        );
        backing.on_lookup_complete(&thread, l_nl2.ino, l_nl2.file_kind);
        assert_no_bookkeeping_for(
            &state,
            attr_nolive.inode,
            attr_nolive.inode,
            l_nl1.backend_id,
        );
        assert_no_bookkeeping_for(
            &state,
            attr_nolive.inode,
            attr_nolive.inode,
            l_nl2.backend_id,
        );
        let _ = transport;
    }

    #[test]
    fn failed_dentry_insert_after_commit_frees_candidate_and_preserves_pinned_old_inode() {
        let UnitBackingFixture {
            transport,
            mount,
            state,
            backing,
            quiescence,
            fs,
        } = make_unit_backing();
        let thread = quiescence.register();

        // Case 1: Cold lookup where `insert_new_dentry_locked` fails after
        // `register_or_get_inode` committed `h_cand` (no pre-existing `h_old`).
        let attr_cold = mount
            .create(ROOT_INODE, "fail_cold.txt", 0o644, 0, 0)
            .unwrap();
        let (looked_cold, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"fail_cold.txt")
            .unwrap()
            .unwrap();
        let h_cand = alloc_inode_for_entry(&fs, &thread, &looked_cold);
        {
            let pin = thread.pin();
            assert!(
                backing
                    .register_or_get_inode(&pin, &fs, looked_cold.ino, h_cand)
                    .is_none()
            );
        }
        // Kernel frees `h_cand` via `unpin_inode` (`nlink > 0`), then drops `_lookup_complete`.
        backing.on_inode_free_with_thread(
            &thread,
            looked_cold.ino,
            h_cand,
            VOLUME_FILE_KIND,
            looked_cold.backend_id,
            1,
        );
        backing.on_lookup_complete(&thread, looked_cold.ino, looked_cold.file_kind);
        assert_no_bookkeeping_for(
            &state,
            attr_cold.inode,
            attr_cold.inode,
            looked_cold.backend_id,
        );

        // Case 2: Revalidate-purged `h_old` is still pinned when `h_cand` commits in
        // `register_or_get_inode` and then fails `insert_new_dentry_locked`.
        let h_old = Handle::<Inode>::from_raw_parts(100, 1);
        let entry = create_live_regular(&backing, &thread, b"fail_reval.txt", h_old);
        transport.mutate_attr(entry.ino, |a| {
            a.size = 32;
            a.mtime_unix_ms += 10;
        });
        let (looked_reval, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"fail_reval.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked_reval.backend_id, entry.backend_id);
        let h_cand2 = alloc_inode_for_entry(&fs, &thread, &looked_reval);
        {
            let pin = thread.pin();
            assert!(
                backing
                    .register_or_get_inode(&pin, &fs, looked_reval.ino, h_cand2)
                    .is_none()
            );
        }
        // `insert_new_dentry_locked` fails: kernel frees `h_cand2`, then runs `on_lookup_complete`.
        backing.on_inode_free_with_thread(
            &thread,
            looked_reval.ino,
            h_cand2,
            VOLUME_FILE_KIND,
            looked_reval.backend_id,
            1,
        );
        backing.on_lookup_complete(&thread, looked_reval.ino, looked_reval.file_kind);
        {
            let guard = state.table.read().unwrap();
            assert!(!guard.entry_meta.contains_key(&entry.ino));
            assert!(guard.pending_lookups.is_empty());
            assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
            assert_eq!(
                guard.backend_to_vol.get(&entry.backend_id),
                Some(&entry.ino)
            );
            assert_eq!(
                guard.vol_to_backend.get(&entry.ino),
                Some(&entry.backend_id)
            );
            let live = guard.live_vol_inodes.get(&entry.ino).unwrap();
            assert_eq!(live.len(), 1);
            assert!(live.contains_key(&h_old));
        }
        assert_eq!(state.resolve_backend_id(entry.backend_id), Some(entry.ino));
        assert_eq!(state.resolve_vol_ino(entry.ino), Some(entry.ino));

        // When `h_old`'s last pin drops later, all remaining tables clean up completely.
        backing.on_inode_free_with_thread(
            &thread,
            entry.ino,
            h_old,
            VOLUME_FILE_KIND,
            entry.backend_id,
            1,
        );
        assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
    }

    fn alloc_inode_for_entry(
        fs: &Filesystem,
        thread: &RegisteredThread,
        entry: &BackingEntry,
    ) -> Handle<Inode> {
        let spec = CreateInodeSpec {
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
            rdev: entry.rdev,
            file_kind: entry.file_kind,
            backend_id: entry.backend_id,
            size: entry.size,
            symlink_target: entry.symlink_target.clone(),
            evictable: Some(true),
            explicit_ino: Some(entry.ino),
            content: Handle::INVALID,
        };
        fs.alloc_inode(thread, &spec)
            .expect("alloc_inode for lookup candidate must succeed")
    }

    #[test]
    fn on_inode_materialized_does_not_steal_ownerless_record_from_moved_dir() {
        let transport = UnitMockTransport::new();
        let blobs = UnitBlobs::new();
        let mnt = make_unit_vfs_mount(transport, blobs, JobId::new(1, 520));
        let thread = mnt.domain.register();

        mnt.vfs
            .mkdir(&thread, mnt.ctx, b"/vol/old_dir", 0o755)
            .unwrap();
        let dir_ino = mnt.vfs.stat(&thread, mnt.ctx, b"/vol/old_dir").unwrap().ino;
        mnt.vfs
            .symlink(&thread, mnt.ctx, b"/target", b"/vol/old_dir/sym")
            .unwrap();

        let state = Arc::clone(&mnt.handle.volume_fs().state);
        let fs = Arc::clone(&mnt.handle.volume_fs().fs);
        let h_old = state
            .table
            .read()
            .unwrap()
            .entry_meta
            .get(&dir_ino)
            .and_then(|m| m.inode)
            .expect("old_dir must have live inode handle");
        // Use a separate registry so dropping `backing` does not unregister `mnt`.
        let backing = VolumeFsBacking {
            state: Arc::clone(&state),
            registry: VolumeFsRegistry::new(),
        };

        // Exact kernel callback order from the review:
        // 1. Rename commits on the volume service and stashes `pending_rename_attrs`.
        backing
            .rename_entry_in_backing(&thread, ROOT_INODE, b"old_dir", ROOT_INODE, b"new_dir", 0)
            .unwrap();
        // 2. Concurrent cold lookup of `"new_dir"` stages, commits for `h_new`, and completes
        //    lookup bookkeeping, then pauses before `on_inode_materialized(dir_ino, h_new)`.
        let (looked, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"new_dir")
            .unwrap()
            .unwrap();
        assert_eq!(looked.ino, dir_ino);
        let h_new = alloc_inode_for_entry(&fs, &thread, &looked);
        assert_ne!(h_new, h_old);
        {
            let pin = thread.pin();
            assert!(
                backing
                    .register_or_get_inode(&pin, &fs, looked.ino, h_new)
                    .is_none()
            );
        }
        backing.on_lookup_complete(&thread, looked.ino, looked.file_kind);
        // 3. Rename runs locally, replacing `h_new` (`replaced_ino == Some(dir_ino)`); because
        //    two inodes (`h_old`, `h_new`) are registered, `entry_meta[dir_ino]` has no owner.
        backing.on_entry_renamed(
            ROOT_INODE,
            b"old_dir",
            ROOT_INODE,
            b"new_dir",
            dir_ino,
            Some(dir_ino),
            true,
        );
        assert_eq!(
            state
                .table
                .read()
                .unwrap()
                .entry_meta
                .get(&dir_ino)
                .and_then(|m| m.inode),
            None,
            "on_entry_renamed with two live inodes must leave entry_meta without an owner"
        );
        // 4. Stalled lookup resumes `on_inode_materialized(dir_ino, h_new)`, then `h_new`
        //    frees with `nlink == 0` when its replaced dentry drops its last pin.
        backing.on_inode_materialized(dir_ino, h_new);
        backing.on_inode_free_with_thread(
            &thread,
            dir_ino,
            h_new,
            looked.file_kind,
            looked.backend_id,
            0,
        );

        // 5. Moved inode `h_old` still has `vfs_to_vol` and `vol_to_vfs`, and its record is
        //    owned by `h_old` or has no owner, never `h_new`.
        {
            let guard = state.table.read().unwrap();
            assert_eq!(
                guard.vfs_to_vol.get(&dir_ino),
                Some(&dir_ino),
                "h_new free must not remove vfs_to_vol for live moved dir h_old"
            );
            assert!(
                guard
                    .vol_to_vfs
                    .get(&dir_ino)
                    .is_some_and(|inos| inos.contains(&dir_ino)),
                "h_new free must not remove vol_to_vfs for live moved dir h_old"
            );
            let meta = guard
                .entry_meta
                .get(&dir_ino)
                .expect("entry_meta for live moved dir h_old must survive h_new free");
            assert_eq!(meta.name, "new_dir");
            assert_ne!(
                meta.inode,
                Some(h_new),
                "entry_meta must never be owned by dead replaced inode h_new"
            );
            assert!(
                meta.inode.is_none() || meta.inode == Some(h_old),
                "entry_meta must be owned by h_old or ownerless, got {:?}",
                meta.inode
            );
            let live = guard
                .live_vol_inodes
                .get(&dir_ino)
                .expect("live_vol_inodes must still track h_old");
            assert_eq!(live.len(), 1);
            assert!(live.contains_key(&h_old));
        }

        // 6. Symlink under the moved directory survives the next lookup (`revalidate`
        //    must succeed so `d_old` is not purged with its cached symlink child).
        assert!(
            backing.revalidate(&thread, dir_ino) != Revalidated::Stale,
            "moved directory must still revalidate true after h_new free"
        );
        let sym_st = mnt
            .vfs
            .lstat(&thread, mnt.ctx, b"/vol/old_dir/sym")
            .expect("symlink under moved directory must survive the next lookup");
        assert!(is_symlink(sym_st.mode));
        let target = mnt
            .vfs
            .readlink(&thread, mnt.ctx, b"/vol/old_dir/sym")
            .expect("readlink on surviving symlink must succeed");
        assert_eq!(target.as_slice(), b"/target");
    }

    #[test]
    fn lookup_commit_maps_candidate_backend_id_across_concurrent_create_and_second_lookup() {
        for free_created_first in [true, false] {
            let UnitBackingFixture {
                transport: _,
                mount,
                state,
                backing,
                quiescence,
                fs,
            } = make_unit_backing();
            let thread = quiescence.register();

            // Thread C creates `"f"` on the volume service (`vol_ino`) and pauses before
            // recording its `backend_id`; a second mount renames `"f"` -> `"g"`.
            let attr = mount.create(ROOT_INODE, "f", 0o644, 0, 0).unwrap();
            let vol_ino = attr.inode;
            mount.rename(ROOT_INODE, "f", ROOT_INODE, "g").unwrap();

            // Lookup 1 of `"g"` sees no `vol_to_backend[vol_ino]`, allocates fresh `bid1`,
            // stages `pending_lookups[vol_ino]`, and pauses before `parent_guard`.
            let (looked1, _) = backing
                .lookup_with_thread(&thread, ROOT_INODE, b"g")
                .unwrap()
                .unwrap();
            assert_eq!(looked1.ino, vol_ino);
            let bid1 = looked1.backend_id;
            assert_ne!(bid1, 0);

            // Thread C resumes `create_entry_in_backing` + `on_entry_created`, recording
            // `bid_c` for `vol_ino` and attaching live created inode `h_c`.
            let (spec_c, _) = backing
                .prepare_regular_file(&thread, 0o644)
                .unwrap()
                .unwrap();
            let bid_c = spec_c.backend_id;
            assert_ne!(bid_c, bid1);
            let mut spec_c_with_ino = spec_c.clone();
            spec_c_with_ino.explicit_ino = Some(vol_ino);
            let h_c = fs.alloc_inode(&thread, &spec_c_with_ino).unwrap();
            {
                let mut guard = state.table.write().unwrap();
                guard.link_vfs_to_vol(vol_ino, vol_ino);
                guard.backend_to_vol.insert(bid_c, vol_ino);
                guard.vol_to_backend.insert(vol_ino, bid_c);
                guard.entry_meta.insert(
                    vol_ino,
                    CachedEntryMeta {
                        inode: None,
                        vol_ino,
                        parent_vol_ino: ROOT_INODE,
                        name: "f".to_owned(),
                        attr: attr.clone(),
                    },
                );
            }
            backing.on_entry_created(ROOT_INODE, b"f", vol_ino, h_c, spec_c.mode, bid_c);

            // Lookup 2 of `"g"` sees `vol_to_backend[vol_ino] == bid_c`.
            let (looked2, _) = backing
                .lookup_with_thread(&thread, ROOT_INODE, b"g")
                .unwrap()
                .unwrap();
            assert_eq!(looked2.ino, vol_ino);
            assert_eq!(looked2.backend_id, bid_c);

            // Lookup 1 acquires `parent_guard` first, allocates `h_1` carrying `bid1`, commits
            // via `register_or_get_inode`, and completes lookup.
            let h_1 = alloc_inode_for_entry(&fs, &thread, &looked1);
            {
                let pin = thread.pin();
                assert!(
                    backing
                        .register_or_get_inode(&pin, &fs, looked1.ino, h_1)
                        .is_none()
                );
            }
            backing.on_lookup_complete(&thread, looked1.ino, looked1.file_kind);
            // Lookup 2 sees the cached entry, discards `looked2`, and completes lookup.
            backing.on_lookup_complete(&thread, looked2.ino, looked2.file_kind);

            assert!(state.table.read().unwrap().pending_lookups.is_empty());
            {
                let guard = state.table.read().unwrap();
                assert_eq!(guard.backend_to_vol.get(&bid1), Some(&vol_ino));
                assert_eq!(guard.backend_to_vol.get(&bid_c), Some(&vol_ino));
                assert_eq!(guard.vol_to_backend.get(&vol_ino), Some(&bid1));
            }

            // Both `h_1` (`bid1`) and `h_c` (`bid_c`) must resolve and open cleanly.
            assert_eq!(
                state.resolve_backend_id(bid1),
                Some(vol_ino),
                "free_created_first={free_created_first}: accepted inode bid1 must resolve"
            );
            let (tok1, aux1) = backing
                .registry
                .on_open(&thread, bid1, FsOpenFlags::RDONLY)
                .expect("open of accepted inode h_1 must succeed");
            backing.registry.abort_open(&thread, tok1, aux1);

            assert_eq!(
                state.resolve_backend_id(bid_c),
                Some(vol_ino),
                "free_created_first={free_created_first}: created inode bid_c must resolve"
            );
            let (tok_c, aux_c) = backing
                .registry
                .on_open(&thread, bid_c, FsOpenFlags::RDONLY)
                .expect("open of created inode h_c must succeed");
            backing.registry.abort_open(&thread, tok_c, aux_c);

            // Free the two live inodes in either order; the survivor must keep resolving
            // until freed, and after both free no backend map entry may remain.
            let (first_h, first_bid, second_h, second_bid) = if free_created_first {
                (h_c, bid_c, h_1, bid1)
            } else {
                (h_1, bid1, h_c, bid_c)
            };

            backing.on_inode_free_with_thread(
                &thread,
                vol_ino,
                first_h,
                VOLUME_FILE_KIND,
                first_bid,
                1,
            );
            {
                let guard = state.table.read().unwrap();
                assert!(
                    !guard.backend_to_vol.contains_key(&first_bid),
                    "free_created_first={free_created_first}: freed inode's backend_id must be removed"
                );
                assert_eq!(guard.backend_to_vol.get(&second_bid), Some(&vol_ino));
                assert_eq!(guard.vol_to_backend.get(&vol_ino), Some(&second_bid));
            }
            assert_eq!(
                state.resolve_backend_id(second_bid),
                Some(vol_ino),
                "free_created_first={free_created_first}: surviving inode must still resolve after first free"
            );
            let (tok_s, aux_s) = backing
                .registry
                .on_open(&thread, second_bid, FsOpenFlags::RDONLY)
                .expect("open of surviving inode must succeed after first free");
            backing.registry.abort_open(&thread, tok_s, aux_s);

            backing.on_inode_free_with_thread(
                &thread,
                vol_ino,
                second_h,
                VOLUME_FILE_KIND,
                second_bid,
                1,
            );
            {
                let guard = state.table.read().unwrap();
                assert!(
                    guard.backend_to_vol.is_empty(),
                    "free_created_first={free_created_first}: backend_to_vol leaked after all inodes freed: {:?}",
                    guard.backend_to_vol
                );
                assert!(
                    guard.vol_to_backend.is_empty(),
                    "free_created_first={free_created_first}: vol_to_backend leaked after all inodes freed: {:?}",
                    guard.vol_to_backend
                );
            }
            assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid1);
            assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid_c);
        }
    }

    #[test]
    fn two_cold_lookups_with_different_fresh_backend_ids_only_accepted_id_is_recorded() {
        let UnitBackingFixture {
            transport: _,
            mount,
            state,
            backing,
            quiescence,
            fs,
        } = make_unit_backing();
        let thread = quiescence.register();

        let attr = mount.create(ROOT_INODE, "cold.txt", 0o644, 0, 0).unwrap();
        let vol_ino = attr.inode;

        // Two cold lookups in flight before any commit: each gets a distinct fresh id
        // recorded nowhere until a commit.
        let (looked1, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"cold.txt")
            .unwrap()
            .unwrap();
        let (looked2, _) = backing
            .lookup_with_thread(&thread, ROOT_INODE, b"cold.txt")
            .unwrap()
            .unwrap();
        assert_eq!(looked1.ino, vol_ino);
        assert_eq!(looked2.ino, vol_ino);
        let bid1 = looked1.backend_id;
        let bid2 = looked2.backend_id;
        assert_ne!(bid1, 0);
        assert_ne!(bid2, 0);
        assert_ne!(
            bid1, bid2,
            "two uncached cold lookups must allocate distinct fresh backend ids"
        );
        {
            let guard = state.table.read().unwrap();
            assert!(guard.backend_to_vol.is_empty());
            assert!(guard.vol_to_backend.is_empty());
        }

        // Second lookup is accepted; first lookup is discarded.
        let h_2 = alloc_inode_for_entry(&fs, &thread, &looked2);
        {
            let pin = thread.pin();
            assert!(
                backing
                    .register_or_get_inode(&pin, &fs, looked2.ino, h_2)
                    .is_none()
            );
        }
        backing.on_lookup_complete(&thread, looked2.ino, looked2.file_kind);
        backing.on_lookup_complete(&thread, looked1.ino, looked1.file_kind);

        {
            let guard = state.table.read().unwrap();
            assert!(guard.pending_lookups.is_empty());
            assert!(
                !guard.backend_to_vol.contains_key(&bid1),
                "discarded first lookup's fresh id must be recorded nowhere"
            );
            assert_eq!(guard.backend_to_vol.get(&bid2), Some(&vol_ino));
            assert_eq!(guard.vol_to_backend.get(&vol_ino), Some(&bid2));
        }
        assert_eq!(state.resolve_backend_id(bid1), None);
        assert_eq!(state.resolve_backend_id(bid2), Some(vol_ino));
        let (tok, aux) = backing
            .registry
            .on_open(&thread, bid2, FsOpenFlags::RDONLY)
            .expect("open of accepted second lookup inode must succeed");
        backing.registry.abort_open(&thread, tok, aux);

        backing.on_inode_free_with_thread(&thread, vol_ino, h_2, VOLUME_FILE_KIND, bid2, 1);
        assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid1);
        assert_no_bookkeeping_for(&state, vol_ino, vol_ino, bid2);
    }
}
