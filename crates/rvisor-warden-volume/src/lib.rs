#![forbid(unsafe_code)]

//! Warden client side of shared volumes (`rvisor-warden-volume`).
//!
//! Implements close-to-open shared-volume mounting for sandboxes with zero `unsafe` code
//! and zero external dependencies beyond `rvisor-protocol`, `rvisor-ring`, and
//! `rvisor-kernel-core`:
//!
//! - **Transport & Idempotent Sessions** ([`transport`], [`session`]): [`VolumeTransport`]
//!   trait, safe [`RingVolumeTransport`] over [`rvisor_ring::RingEndpoint`], pluggable
//!   [`BlobUploader`] / [`BlobReader`], and [`VolumeSession`] with monotonic sequence
//!   numbers, epoch-fenced reconnect, held-lease re-presentation, and exactly-once replay.
//! - **Close-to-Open Mount & Extent Cache** ([`mount`], [`cache`]): [`SharedVolumeMount`]
//!   with 4 KiB-aligned local dirty overlay recording base extent versions, strict publish
//!   triggers (`close`, `fsync`, `unlock`, `msync`, `munmap_shared`), and writable shared
//!   mapping gating (`SharedMmapRefused` unless holding an active `Exclusive` lease).
//! - **Local Advisory Byte-Range Locks** ([`locks`]): full Linux POSIX / OFD byte-range
//!   conflict, splitting, and coalescing executed 100% locally under an `Exclusive` lease
//!   with `HandoverLocks` on recall.
//! - **Recall with Progress Reporting** ([`recall`]): chunked dirty publish emitting
//!   `ReportRecallProgress` heartbeats and preserving unpublished data with base versions
//!   when fenced by `StaleLeaseEpoch`.
//! - **Directory Lease Batching** ([`dir_lease`]): reserved inode ranges, local nested
//!   subdirectories, `max_batch_ops` / `max_batch_age` caps, `fsync` creation flushing,
//!   and lock-free-across-RPC deadlock-free cross-directory renames.
//! - **Clone & Resume Snapshots** ([`snapshot`]): [`VolumeMountSnapshot`] manifest
//!   serialization, `restore_resume` keeping leases, and `restore_clone` stripping leases
//!   while preserving strict base-extent version guards.

pub mod bucket;
pub mod cache;
pub mod dir_lease;
pub mod error;
pub mod locks;
pub mod mount;
pub mod proto;
pub mod recall;
pub mod session;
pub mod snapshot;
pub mod transport;
pub mod vfs;

pub use bucket::{
    BUCKET_FILE_KIND, BUCKET_MOUNT_SNAPSHOT_MAGIC, BUCKET_MOUNT_SNAPSHOT_VERSION, BucketBackend,
    BucketError, BucketFs, BucketFsConfig, BucketFsHandle, BucketFsRegistry, BucketFsStats,
    BucketListEntry, BucketListPage, BucketMountSnapshot, BucketObjectMeta, BucketPin,
    BucketSnapshotError, DEFAULT_BUCKET_FS_TYPE, DEFAULT_BUCKET_METADATA_TTL,
    DEFAULT_PAGER_LIST_MAX_KEYS, MAX_OP_RETRIES_AFTER_RECONNECT, MemoryBucketBackend,
    PagerBucketBackend, PagerBucketReconnectConfig, ResolvedBucketRange, StagedWriteHandle,
    normalize_bucket_prefix,
};
pub use cache::{
    ActiveFileLease, CommittedExtent, DirtyPage, DirtyRange, InodeCacheEntry, PAGE_SIZE,
};
pub use dir_lease::{DirLeaseConfig, DirLeaseManager, MAX_SERVER_DIR_BATCH_OPS, SnapshotDirLease};
pub use error::{VolumeClientError, wire_code};
pub use locks::LocalLockTable;
pub use mount::{
    DEFAULT_MAX_CONFLICT_REBASE_RETRIES, DEFAULT_RECALL_RETRY_LIMIT, ExtentConflictPolicy,
    MountConfig, SharedVolumeMount, VolumeCommitResult,
};
pub use proto::{
    BlobSlice, ByteRangeLock, DirBatchOp, DirEntry, DirLeaseEpoch, EXTENT_ALIGN, Extent,
    ExtentBacking, ExtentDelta, ExtentVersion, ExternalExtentRef, ExternalPin, FileKind, HeldLease,
    InodeAttr, InodeId, LeaseEpoch, LeaseMode, LockKind, LockOwner, LockResult,
    MAX_VOLUME_FRAME_LEN, MAX_WAIT_RECALLS_TIMEOUT_MS, MIN_VOLUME_PROTO_VERSION, OpenFlags,
    OpenHandle, ROOT_INODE, RecallNotice, RecallReason, SessionId, SnapshotId, VOLUME_FRAME_MAGIC,
    VOLUME_PROTO_VERSION, VolumeFrameHeader, VolumeFsyncMode, VolumeId, VolumeMessage,
    VolumeRequest, VolumeRequestEnvelope, VolumeResponse, WireVolumeError,
    is_supported_volume_version, negotiate_volume_version,
};
pub use recall::{
    DEFAULT_RECALL_CHUNK_BYTES, DirRecallOutcome, FileRecallOutcome, RecallOutcome,
    SharedMmapRecallPolicy,
};
pub use session::{DEFAULT_MAX_RECONNECT_RETRIES, ReconnectOutcome, SessionInfo, VolumeSession};
pub use snapshot::{
    LINUX_O_ACCMODE, LINUX_O_APPEND, LINUX_O_RDONLY, LINUX_O_RDWR, LINUX_O_WRONLY,
    OpenVolumeInodeDesc, STATELESS_STOP_MAGIC, STATELESS_STOP_VERSION, SnapshotDirtyExtent,
    SnapshotDirtyInode, SnapshotFileLease, SnapshotInodeLocks, SnapshotOpenHandle,
    StatelessVolumeStopState, VOLUME_SNAPSHOT_MAGIC, VOLUME_SNAPSHOT_VERSION, VolumeMountSnapshot,
};
pub use transport::{
    BlobReader, BlobUploader, RelayVolumeTransport, RingVolumePeer, RingVolumeTransport,
    VolumeTransport,
};
pub use vfs::{
    DEFAULT_RECALL_WAIT_TIMEOUT, DEFAULT_VOLUME_FS_TYPE, VOLUME_FILE_KIND, VolumeFs,
    VolumeFsConfig, VolumeFsHandle, VolumeFsRegistry, volume_err_to_errno,
};

/// Kernel lock level corresponding to directory-lease local metadata state.
///
/// Matches [`rvisor_kernel_core::LockLevel::DentryRow`]; no lock at this or any other
/// level is ever held across a [`VolumeTransport`] RPC or blob I/O call.
pub const DIR_LEASE_LOCK_LEVEL: rvisor_kernel_core::LockLevel =
    rvisor_kernel_core::LockLevel::DentryRow;

/// Kernel lock level corresponding to per-inode file content and dirty-extent state.
///
/// Matches [`rvisor_kernel_core::LockLevel::FileContent`]; never held across a
/// [`VolumeTransport`] RPC or blob I/O call.
pub const FILE_CONTENT_LOCK_LEVEL: rvisor_kernel_core::LockLevel =
    rvisor_kernel_core::LockLevel::FileContent;
