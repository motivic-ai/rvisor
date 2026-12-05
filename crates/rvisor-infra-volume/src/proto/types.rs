//! Domain types, requests, responses, and wire error conversions for `rvisor-infra-volume`.

use rvisor_blob::BlobSlice;
use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch, ProjectId, WireError};

use super::{DirLeaseEpoch, ExtentVersion, InodeId, LeaseEpoch, SessionId, SnapshotId, VolumeId};
use crate::error::VolumeError;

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
    /// Single writer: writes and locks stay local until close/fsync/unlock or recall.
    Exclusive = 1,
    /// Concurrent writers: each writer publishes extents on close/fsync/unlock.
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

/// Advisory POSIX byte-range lock kind.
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

/// Outcome of an advisory byte-range [`VolumeRequest::Lock`] call.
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
    pub owner: u64,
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

/// Content pin for a lazily imported external bucket object.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExternalPin {
    /// Immutable object version ID on a versioned bucket.
    VersionId(String),
    /// Object ETag on an unversioned bucket (fails with I/O error if overwritten).
    ETag(String),
}

impl ExternalPin {
    pub fn as_str(&self) -> &str {
        match self {
            Self::VersionId(s) | Self::ETag(s) => s,
        }
    }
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
    /// Immutable content-addressed data blob slice in `rvisor-blob`.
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

/// Dirty extent delta submitted in a [`VolumeRequest::Publish`] or [`DirBatchOp::CreateFile`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtentDelta {
    pub file_offset: u64,
    pub len: u64,
    pub backing: ExtentBacking,
}

/// Conditional compaction replacement entry for [`VolumeRequest::CompactInode`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactSwap {
    /// 4 KiB-aligned starting file offset.
    pub file_offset: u64,
    /// Byte length of the compacted range.
    pub len: u64,
    /// Expected `(extent_file_offset, expected_version)` pairs for every extent in `[file_offset, file_offset + len)`.
    pub expected_versions: Vec<(u64, u64)>,
    /// Newly packed replacement backing (typically a cap-sized `BlobSlice`).
    pub new_backing: ExtentBacking,
}

impl CompactSwap {
    /// Construct a single-extent conditional swap.
    pub fn single(
        file_offset: u64,
        len: u64,
        expected_version: ExtentVersion,
        new_backing: ExtentBacking,
    ) -> Self {
        Self {
            file_offset,
            len,
            expected_versions: vec![(file_offset, expected_version)],
            new_backing,
        }
    }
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
    pub fn map_to_canonical(&self, uid: u32, gid: u32) -> Result<(u32, u32), VolumeError> {
        match *self {
            Self::Passthrough => Ok((uid, gid)),
            Self::Offset {
                uid_offset,
                gid_offset,
            } => {
                let mapped_uid = uid.checked_add(uid_offset).ok_or_else(|| {
                    VolumeError::InvalidArgument(format!(
                        "uid {uid} + offset {uid_offset} overflows u32"
                    ))
                })?;
                let mapped_gid = gid.checked_add(gid_offset).ok_or_else(|| {
                    VolumeError::InvalidArgument(format!(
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

    /// Map canonical `(uid, gid)` back into guest-visible coordinates if applicable.
    pub fn map_from_canonical(&self, uid: u32, gid: u32) -> (u32, u32) {
        match *self {
            Self::Passthrough => (uid, gid),
            Self::Offset {
                uid_offset,
                gid_offset,
            } => (
                uid.saturating_sub(uid_offset),
                gid.saturating_sub(gid_offset),
            ),
            Self::Squash {
                uid: sq_uid,
                gid: sq_gid,
            } => (sq_uid, sq_gid),
        }
    }
}

/// Per-volume configuration: tenancy, quotas, ownership mapping, and CoW flush threshold.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeConfig {
    pub tenant_id: ProjectId,
    /// Maximum total logical bytes across all files in the volume (`0` = unlimited).
    pub max_bytes: u64,
    /// Maximum total live inodes in the volume (`0` = unlimited).
    pub max_inodes: u64,
    /// Ownership UID/GID mapping policy.
    pub ownership: OwnershipMap,
    /// Number of dirty mutations between automatic CoW `VolumeTreeNode` root flushes (`0` = default 64).
    pub flush_threshold_ops: u32,
}

impl Default for VolumeConfig {
    fn default() -> Self {
        Self {
            tenant_id: 0,
            max_bytes: 0,
            max_inodes: 0,
            ownership: OwnershipMap::Passthrough,
            flush_threshold_ops: 64,
        }
    }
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

/// Descriptor for an external bucket object imported via [`VolumeRequest::ImportBucketPrefix`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportedBucketObject {
    pub key: String,
    pub size: u64,
    pub pin: ExternalPin,
    pub mtime_unix_ms: u64,
}

/// Garbage-collection root set reported by [`VolumeRequest::QueryGcRoots`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeGcRoots {
    /// Current committed `VolumeTreeNode` root blob plus all retained snapshot root blobs.
    pub root_index_blobs: Vec<BlobId>,
    /// Data/index blobs referenced in the bounded unflushed tail since the last root flush.
    pub unflushed_tail_blobs: Vec<BlobId>,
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

impl From<&VolumeError> for WireVolumeError {
    fn from(err: &VolumeError) -> Self {
        Self {
            code: err.wire_code(),
            message: err.to_string(),
        }
    }
}

fn parse_not_leader_message(message: &str) -> (LeaderTerm, Option<String>) {
    let term = message
        .split_once("at term ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(LeaderTerm)
        .unwrap_or(LeaderTerm(0));
    let leader_hint = message
        .split_once("(leader hint: ")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .filter(|hint| !hint.is_empty())
        .map(str::to_owned);
    (term, leader_hint)
}

impl From<WireVolumeError> for VolumeError {
    fn from(err: WireVolumeError) -> Self {
        if err.code == 27 {
            let (term, leader_hint) = parse_not_leader_message(&err.message);
            return Self::NotLeader { leader_hint, term };
        }
        Self::Remote {
            code: err.code,
            message: err.message,
        }
    }
}

/// Client RPC request wrapped with its session identifier and idempotency sequence number.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VolumeRequestEnvelope {
    pub session_id: SessionId,
    pub seq: u64,
    pub request: VolumeRequest,
}

/// All metadata RPC requests served by `rvisor-infra-volume`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeRequest {
    CreateVolume {
        volume_id: VolumeId,
        config: VolumeConfig,
    },
    GetVolumeInfo {
        volume_id: VolumeId,
    },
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
        owner: u64,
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
    SnapshotVolume {
        volume_id: VolumeId,
        quiesce: bool,
    },
    CompactInode {
        inode: InodeId,
        replacements: Vec<CompactSwap>,
    },
    ImportBucketPrefix {
        volume_id: VolumeId,
        grant_id: u64,
        bucket: String,
        prefix: String,
        target_dir: InodeId,
        objects: Vec<ImportedBucketObject>,
        eager: bool,
    },
    ExportBucketPrefix {
        volume_id: VolumeId,
        bucket: String,
        prefix: String,
        source_dir: InodeId,
    },
    QueryGcRoots {
        volume_id: VolumeId,
    },
    QueryAllGcRoots {
        cursor: Option<BlobId>,
        limit: u32,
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
    /// Open a read-only session pinned to an immutable content-addressed volume snapshot root.
    OpenSnapshotSession {
        volume_id: VolumeId,
        tenant_id: ProjectId,
        job_id: JobId,
        placement_epoch: PlacementEpoch,
        client_instance: u64,
        snapshot_root: BlobId,
    },
    /// Long-poll for pending recall notices for `(volume_id, job_id)` up to `timeout_ms`
    /// (server-capped at [`super::MAX_WAIT_RECALLS_TIMEOUT_MS`]).
    WaitRecalls {
        volume_id: VolumeId,
        job_id: JobId,
        timeout_ms: u32,
    },
    /// Non-destructive read-only advisory byte-range lock conflict check (tag `35`).
    QueryLock {
        inode: InodeId,
        owner: u64,
        kind: LockKind,
        start: u64,
        len: u64,
    },
}

/// RPC response payloads returned by `rvisor-infra-volume`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeResponse {
    Unit,
    VolumeCreated {
        volume_id: VolumeId,
        root_inode: InodeId,
        root_blob: BlobId,
    },
    VolumeInfo {
        volume_id: VolumeId,
        config: VolumeConfig,
        committed_root: BlobId,
        log_index: u64,
        used_bytes: u64,
        used_inodes: u64,
        snapshot_count: u64,
    },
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
    Snapshot {
        snapshot_id: SnapshotId,
        root_blob: BlobId,
        log_index: u64,
    },
    Compact {
        swapped_offsets: Vec<u64>,
        skipped_offsets: Vec<u64>,
    },
    ImportBucket {
        files_imported: u64,
        dirs_created: u64,
        bytes_imported: u64,
    },
    ExportBucket {
        files_exported: u64,
        bytes_exported: u64,
        materialized_extents: u64,
        rewritten_snapshots: u64,
    },
    GcRoots(VolumeGcRoots),
    AllGcRoots {
        roots: Vec<BlobId>,
        has_more: bool,
        root_set_epoch: u64,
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
}
