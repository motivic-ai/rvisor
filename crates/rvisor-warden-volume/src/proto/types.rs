//! Domain types, requests, responses, and ownership mapping for `rvisor-warden-volume`.

use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch, ProjectId, WireError};

use super::{
    DirLeaseEpoch, ExtentVersion, InodeId, LeaseEpoch, LockOwner, SessionId, SnapshotId, VolumeId,
};

/// Per-volume `fsync` durability policy.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum VolumeFsyncMode {
    /// Upload dirty extents to remote durable storage and publish metadata before `fsync` returns.
    #[default]
    RemoteDurable = 1,
    /// Acknowledge `fsync` locally without waiting for remote publish/durability.
    ///
    /// Note: `unlock` on shared-write files ALWAYS publishes dirty data to the service
    /// before releasing the lock regardless of this mode.
    LocalOnly = 2,
}

impl VolumeFsyncMode {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::RemoteDurable),
            2 => Ok(Self::LocalOnly),
            other => Err(WireError::InvalidDiscriminant {
                field: "volume_fsync_mode",
                value: u64::from(other),
            }),
        }
    }
}

/// Open flags supplied to `SharedVolumeMount::open`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub truncate: bool,
    pub append: bool,
    /// Optional explicit lease mode requested when opening for write.
    /// When `None` and `write == true`, the client attempts `Exclusive` first and
    /// falls back to `SharedWrite` if another holder already owns a conflicting lease.
    pub requested_lease: Option<LeaseMode>,
}

impl OpenFlags {
    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
        truncate: false,
        append: false,
        requested_lease: None,
    };

    pub const WRITE_ONLY: Self = Self {
        read: false,
        write: true,
        truncate: false,
        append: false,
        requested_lease: None,
    };

    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
        truncate: false,
        append: false,
        requested_lease: None,
    };

    pub const READ_WRITE_TRUNC: Self = Self {
        read: true,
        write: true,
        truncate: true,
        append: false,
        requested_lease: None,
    };

    pub const SHARED_WRITE: Self = Self {
        read: true,
        write: true,
        truncate: false,
        append: false,
        requested_lease: Some(LeaseMode::SharedWrite),
    };

    pub const EXCLUSIVE_WRITE: Self = Self {
        read: true,
        write: true,
        truncate: false,
        append: false,
        requested_lease: Some(LeaseMode::Exclusive),
    };

    pub const fn with_append(mut self) -> Self {
        self.append = true;
        self
    }

    pub const fn with_truncate(mut self) -> Self {
        self.truncate = true;
        self
    }

    pub const fn with_lease_mode(mut self, mode: LeaseMode) -> Self {
        self.requested_lease = Some(mode);
        self
    }
}

/// Inode file kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum FileKind {
    Regular = 1,
    Directory = 2,
    Symlink = 3,
}

impl FileKind {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Regular),
            2 => Ok(Self::Directory),
            3 => Ok(Self::Symlink),
            other => Err(WireError::InvalidDiscriminant {
                field: "file_kind",
                value: u64::from(other),
            }),
        }
    }
}

/// File lease mode.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LeaseMode {
    /// Single writer: writes and advisory byte-range locks stay local until close/fsync/recall.
    Exclusive = 1,
    /// Concurrent writers: writes buffer locally and publish on close/fsync/unlock/msync.
    SharedWrite = 2,
}

impl LeaseMode {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Exclusive),
            2 => Ok(Self::SharedWrite),
            other => Err(WireError::InvalidDiscriminant {
                field: "lease_mode",
                value: u64::from(other),
            }),
        }
    }
}

/// Advisory byte-range lock kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LockKind {
    Shared = 1,
    Exclusive = 2,
    Unlock = 3,
}

impl LockKind {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Shared),
            2 => Ok(Self::Exclusive),
            3 => Ok(Self::Unlock),
            other => Err(WireError::InvalidDiscriminant {
                field: "lock_kind",
                value: u64::from(other),
            }),
        }
    }
}

/// Outcome of an advisory byte-range lock request.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LockResult {
    Acquired = 1,
    Contended = 2,
}

impl LockResult {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::Acquired),
            2 => Ok(Self::Contended),
            other => Err(WireError::InvalidDiscriminant {
                field: "lock_result",
                value: u64::from(other),
            }),
        }
    }
}

/// Single advisory byte-range lock descriptor (`len == 0` means to EOF).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ByteRangeLock {
    pub owner: LockOwner,
    pub kind: LockKind,
    pub start: u64,
    pub len: u64,
}

/// Lease re-presented by a job when opening a new session after move, resume, or relay restart.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum HeldLease {
    File {
        inode: InodeId,
        mode: LeaseMode,
        epoch: LeaseEpoch,
    },
    Dir {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
}

/// Byte slice within an immutable content-addressed data blob.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct BlobSlice {
    pub blob_id: BlobId,
    pub offset: u32,
    pub len: u32,
}

/// Content pin for a lazily imported external bucket object.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExternalPin {
    /// Immutable object version ID on a versioned bucket.
    VersionId(String),
    /// Object ETag on an unversioned bucket.
    ETag(String),
}

/// Reference to a pinned byte range in an external object-storage bucket.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ExternalExtentRef {
    pub grant_id: u64,
    pub bucket: String,
    pub key: String,
    pub pin: ExternalPin,
    pub offset: u64,
    pub len: u64,
}

/// Storage backing for a file extent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExtentBacking {
    /// Immutable content-addressed data blob slice.
    Blob(BlobSlice),
    /// Lazily imported pinned external bucket range.
    External(ExternalExtentRef),
}

impl ExtentBacking {
    pub fn byte_len(&self) -> u64 {
        match self {
            Self::Blob(slice) => u64::from(slice.len),
            Self::External(ext) => ext.len,
        }
    }
}

/// Committed 4 KiB-aligned extent entry inside an inode's extent map.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Extent {
    pub file_offset: u64,
    pub len: u64,
    pub backing: ExtentBacking,
    pub version: ExtentVersion,
}

/// Dirty extent delta submitted in [`VolumeRequest::Publish`] or [`DirBatchOp::CreateFile`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtentDelta {
    pub file_offset: u64,
    pub len: u64,
    pub backing: ExtentBacking,
}

pub(crate) fn valid_symlink_target(target: &[u8]) -> bool {
    (1..=4095).contains(&target.len()) && !target.contains(&0)
}

/// POSIX-like inode attributes returned by namespace operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InodeAttr {
    /// Raw pathname bytes, present only for symlinks.
    pub symlink_target: Option<Vec<u8>>,
    pub inode: InodeId,
    pub parent: InodeId,
    pub kind: FileKind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime_unix_ms: u64,
    pub atime_unix_ms: u64,
    pub nlink: u32,
}

impl InodeAttr {
    pub(crate) fn checked_target(&self) -> Result<Option<&[u8]>, WireError> {
        match (self.kind, self.symlink_target.as_deref()) {
            (FileKind::Symlink, Some(target))
                if target.len() as u64 == self.size && valid_symlink_target(target) =>
            {
                Ok(Some(target))
            }
            (FileKind::Regular | FileKind::Directory, None) => Ok(None),
            _ => Err(WireError::InvalidField("invalid symlink target")),
        }
    }
}

/// Single directory entry returned by [`VolumeRequest::Readdir`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirEntry {
    pub name: String,
    pub inode: InodeId,
    pub kind: FileKind,
}

/// Batched directory-lease mutation submitted in [`VolumeRequest::PublishDirBatch`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirBatchOp {
    CreateFile {
        parent: InodeId,
        inode: InodeId,
        name: String,
        mode: u32,
        uid: u32,
        gid: u32,
        extents: Vec<ExtentDelta>,
        size: u64,
        mtime_unix_ms: u64,
    },
    Mkdir {
        parent: InodeId,
        inode: InodeId,
        name: String,
        mode: u32,
        uid: u32,
        gid: u32,
        mtime_unix_ms: u64,
    },
    Symlink {
        parent: InodeId,
        inode: InodeId,
        name: String,
        target: Vec<u8>,
        mode: u32,
        uid: u32,
        gid: u32,
        mtime_unix_ms: u64,
    },
    Unlink {
        parent: InodeId,
        name: String,
        is_dir: bool,
    },
    Setattr {
        inode: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        mtime_unix_ms: Option<u64>,
    },
}

/// Reason a lease recall was issued.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum RecallReason {
    WriteConflict = 1,
    ExclusiveConflict = 2,
    DirLookup = 3,
    DirMutation = 4,
    SnapshotQuiesce = 5,
    TruncateConflict = 6,
    RenameConflict = 7,
}

impl RecallReason {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::WriteConflict),
            2 => Ok(Self::ExclusiveConflict),
            3 => Ok(Self::DirLookup),
            4 => Ok(Self::DirMutation),
            5 => Ok(Self::SnapshotQuiesce),
            6 => Ok(Self::TruncateConflict),
            7 => Ok(Self::RenameConflict),
            other => Err(WireError::InvalidDiscriminant {
                field: "recall_reason",
                value: u64::from(other),
            }),
        }
    }
}

/// Push or polled lease recall notification delivered to a lease-holding job.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecallNotice {
    FileRecall {
        volume_id: VolumeId,
        inode: InodeId,
        epoch: LeaseEpoch,
        reason: RecallReason,
    },
    DirRecall {
        volume_id: VolumeId,
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
        reason: RecallReason,
    },
}

/// Structured wire-level RPC error returned inside [`VolumeMessage::Response`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WireVolumeError {
    pub code: u16,
    pub message: String,
}

/// Client RPC request wrapped with its session identifier and idempotency sequence number.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeRequestEnvelope {
    pub session_id: SessionId,
    pub seq: u64,
    pub request: VolumeRequest,
}

/// Client-facing volume metadata RPC requests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeRequest {
    OpenSession {
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        held_leases: Vec<HeldLease>,
    },
    Lookup {
        parent: InodeId,
        name: String,
    },
    Readdir {
        dir: InodeId,
    },
    Getattr {
        inode: InodeId,
    },
    Setattr {
        inode: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        mtime_unix_ms: Option<u64>,
        atime_unix_ms: Option<u64>,
    },
    Create {
        parent: InodeId,
        name: String,
        mode: u32,
        uid: u32,
        gid: u32,
        exclusive: bool,
    },
    Mkdir {
        parent: InodeId,
        name: String,
        mode: u32,
        uid: u32,
        gid: u32,
    },
    Symlink {
        parent: InodeId,
        name: String,
        target: Vec<u8>,
        mode: u32,
        uid: u32,
        gid: u32,
    },
    Unlink {
        parent: InodeId,
        name: String,
        is_dir: bool,
    },
    Rename {
        old_parent: InodeId,
        old_name: String,
        new_parent: InodeId,
        new_name: String,
    },
    Truncate {
        inode: InodeId,
        new_size: u64,
        lease_epoch: Option<LeaseEpoch>,
        mtime_unix_ms: u64,
    },
    AcquireLease {
        inode: InodeId,
        mode: LeaseMode,
    },
    ReleaseLease {
        inode: InodeId,
        epoch: LeaseEpoch,
    },
    Publish {
        inode: InodeId,
        lease_epoch: LeaseEpoch,
        deltas: Vec<ExtentDelta>,
        mtime_unix_ms: u64,
        expected_base_versions: Option<Vec<(u64, u64)>>,
    },
    Lock {
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    },
    HandoverLocks {
        inode: InodeId,
        lease_epoch: LeaseEpoch,
        locks: Vec<ByteRangeLock>,
    },
    AcquireDirLease {
        dir_inode: InodeId,
        reserved_ino_count: u32,
    },
    ReleaseDirLease {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
    },
    PublishDirBatch {
        dir_inode: InodeId,
        epoch: DirLeaseEpoch,
        ops: Vec<DirBatchOp>,
    },
    ReportRecallProgress {
        inode: InodeId,
        epoch: LeaseEpoch,
        bytes_remaining: u64,
    },
    AnnouncePause {
        job_id: JobId,
        until_unix_ms: u64,
    },
    PollRecalls {
        volume_id: VolumeId,
        job_id: JobId,
    },
    CheckWritableSharedMmap {
        inode: InodeId,
    },
    GetExtents {
        inode: InodeId,
        after_offset: Option<u64>,
        max_bytes: u32,
    },
    /// Commit a content-addressed volume snapshot (matches `rvisor-infra-volume` tag `23`).
    SnapshotVolume {
        volume_id: VolumeId,
        quiesce: bool,
    },
    /// Open a read-only session pinned to an immutable snapshot root (tag `33`).
    OpenSnapshotSession {
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        snapshot_root: BlobId,
    },
    /// Long-poll for pending recall notices up to `timeout_ms` (tag `34`).
    WaitRecalls {
        volume_id: VolumeId,
        job_id: JobId,
        timeout_ms: u32,
    },
    /// Non-destructive read-only advisory byte-range lock conflict check (tag `35`).
    QueryLock {
        inode: InodeId,
        owner: LockOwner,
        kind: LockKind,
        start: u64,
        len: u64,
    },
}

/// RPC response payloads returned by the volume metadata service or relay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeResponse {
    Unit,
    SessionOpened {
        session_id: SessionId,
        leader_term: LeaderTerm,
        revoked_leases: Vec<HeldLease>,
    },
    Attr {
        attr: InodeAttr,
    },
    Getattr {
        attr: InodeAttr,
        extents: Vec<Extent>,
        has_more_extents: bool,
    },
    Readdir {
        entries: Vec<DirEntry>,
    },
    LeaseGranted {
        epoch: LeaseEpoch,
        size: u64,
        extents: Vec<Extent>,
        has_more_extents: bool,
    },
    LeasePendingRecall {
        holder_job_id: JobId,
    },
    Publish {
        new_size: u64,
        committed_versions: Vec<(u64, u64)>,
    },
    Lock {
        result: LockResult,
        revalidated_size: u64,
        extent_versions: Vec<(u64, u64)>,
        extent_versions_truncated: bool,
    },
    DirLeaseGranted {
        epoch: DirLeaseEpoch,
        ino_start: InodeId,
        ino_count: u32,
        ownership: OwnershipMap,
    },
    DirLeasePendingRecall {
        holder_job_id: JobId,
    },
    PublishDirBatch {
        applied: u32,
    },
    Recalls {
        notices: Vec<RecallNotice>,
    },
    WritableSharedMmapAllowed {
        allowed: bool,
        holder_epoch: Option<LeaseEpoch>,
    },
    Unlinked {
        deleted_inode: InodeId,
    },
    Renamed {
        attr: InodeAttr,
        replaced_inode: Option<InodeId>,
    },
    Extents {
        size: u64,
        extents: Vec<Extent>,
        has_more: bool,
    },
    /// Committed content-addressed snapshot root returned by `SnapshotVolume` (tag `15`).
    Snapshot {
        snapshot_id: SnapshotId,
        root_blob: BlobId,
        log_index: u64,
    },
}

/// Per-volume UID/GID ownership mapping policy.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum OwnershipMap {
    /// Store and report UID/GID unchanged.
    #[default]
    Passthrough,
    /// Shift caller UID/GID by fixed offsets (`canonical = caller + offset`).
    Offset { uid_offset: u32, gid_offset: u32 },
    /// Squash all files/directories to a fixed `(uid, gid)`.
    Squash { uid: u32, gid: u32 },
}

impl OwnershipMap {
    /// Map caller `(uid, gid)` into the volume's canonical `(uid, gid)`.
    pub fn map_to_canonical(
        &self,
        uid: u32,
        gid: u32,
    ) -> Result<(u32, u32), crate::VolumeClientError> {
        match *self {
            Self::Passthrough => Ok((uid, gid)),
            Self::Offset {
                uid_offset,
                gid_offset,
            } => {
                let mapped_uid = uid.checked_add(uid_offset).ok_or_else(|| {
                    crate::VolumeClientError::InvalidArgument(format!(
                        "uid {uid} + offset {uid_offset} overflows u32"
                    ))
                })?;
                let mapped_gid = gid.checked_add(gid_offset).ok_or_else(|| {
                    crate::VolumeClientError::InvalidArgument(format!(
                        "gid {gid} + offset {gid_offset} overflows u32"
                    ))
                })?;
                Ok((mapped_uid, mapped_gid))
            }
            Self::Squash {
                uid: sq_uid,
                gid: sq_gid,
            } => Ok((sq_uid, sq_gid)),
        }
    }
}
