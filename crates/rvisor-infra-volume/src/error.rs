//! Error types for `rvisor-infra-volume`.

use std::fmt;
use std::io;

use rvisor_blob::BlobError;
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch, TenantId, WireError};

/// Quota dimension that was exceeded.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum QuotaKind {
    Bytes = 1,
    Inodes = 2,
}

impl QuotaKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Bytes),
            2 => Some(Self::Inodes),
            _ => None,
        }
    }
}

/// Errors returned by the volume metadata service, log, tree codec, and wire protocol.
#[derive(Debug)]
pub enum VolumeError {
    /// Volume ID does not exist.
    NoSuchVolume(u64),
    /// Volume ID already exists.
    VolumeAlreadyExists(u64),
    /// Target inode or directory entry does not exist.
    NotFound(String),
    /// Target directory entry already exists.
    AlreadyExists(String),
    /// Expected a directory inode, got a non-directory.
    NotDir(u64),
    /// Expected a non-directory inode, got a directory.
    IsDir(u64),
    /// Directory is not empty and cannot be removed or replaced.
    NotEmpty(u64),
    /// Rename would introduce a cycle in the directory hierarchy.
    LoopDetected { src: u64, dst_parent: u64 },
    /// Session ID is unknown or was superseded by a higher placement epoch.
    StaleSession(u64),
    /// Attempted to open a session with a placement epoch older than the active session.
    StalePlacementEpoch {
        current: PlacementEpoch,
        offered: PlacementEpoch,
    },
    /// Operation carried a stale or missing lease epoch.
    StaleLeaseEpoch {
        inode: u64,
        expected: Option<u64>,
        provided: u64,
    },
    /// Publish failed because an extent's current version did not match the expected base version.
    ExtentVersionConflict {
        inode: u64,
        file_offset: u64,
        expected: u64,
        actual: u64,
    },
    /// Operation cannot proceed yet because a conflicting file lease is being recalled.
    LeasePendingRecall { inode: u64, holder_job_id: JobId },
    /// Operation cannot proceed yet because a conflicting directory lease is being recalled.
    DirLeasePendingRecall {
        dir_inode: u64,
        holder_job_id: JobId,
    },
    /// A quiescing snapshot is waiting for active lease holders to flush and release.
    QuiescePending { pending_holders: Vec<JobId> },
    /// New lease grants are temporarily paused while a quiescing snapshot drains active leases.
    QuiesceInProgress(u64),
    /// Writable shared mapping is permitted only while holding an exclusive file lease.
    ExclusiveLeaseRequired(u64),
    /// Volume byte or inode quota would be exceeded.
    QuotaExceeded {
        kind: QuotaKind,
        used: u64,
        limit: u64,
    },
    /// Caller is not authorized for the requested volume or inode operation.
    PermissionDenied(String),
    /// Operation argument failed validation (alignment, filename, bounds, etc.).
    InvalidArgument(String),
    /// External bucket object changed under a pinned lazy import (version/ETag mismatch).
    ExternalPinMismatch {
        bucket: String,
        key: String,
        expected: String,
        actual: Option<String>,
    },
    /// External bucket store is not configured or failed.
    ExternalStore(String),
    /// Persisted WAL or state log is corrupted.
    CorruptLog(String),
    /// Wire framing or payload encoding/decoding error.
    Wire(WireError),
    /// Underlying blob store or index envelope error.
    Blob(BlobError),
    /// Underlying I/O error.
    Io(io::Error),
    /// This replica is not currently the consensus leader for the volume's replicated log.
    NotLeader {
        leader_hint: Option<String>,
        term: LeaderTerm,
    },
    /// Caller's tenant is not authorized to access the target volume.
    TenantMismatch {
        volume_id: u64,
        caller_tenant: TenantId,
    },
    /// Structured error received from a remote volume server over the wire.
    Remote { code: u16, message: String },
}

impl VolumeError {
    /// Stable wire error code discriminant for RPC responses.
    pub fn wire_code(&self) -> u16 {
        match self {
            Self::NoSuchVolume(_) => 1,
            Self::VolumeAlreadyExists(_) => 2,
            Self::NotFound(_) => 3,
            Self::AlreadyExists(_) => 4,
            Self::NotDir(_) => 5,
            Self::IsDir(_) => 6,
            Self::NotEmpty(_) => 7,
            Self::LoopDetected { .. } => 8,
            Self::StaleSession(_) => 9,
            Self::StalePlacementEpoch { .. } => 10,
            Self::StaleLeaseEpoch { .. } => 11,
            Self::ExtentVersionConflict { .. } => 12,
            Self::LeasePendingRecall { .. } => 13,
            Self::DirLeasePendingRecall { .. } => 14,
            Self::QuiescePending { .. } => 15,
            Self::QuiesceInProgress(_) => 16,
            Self::ExclusiveLeaseRequired(_) => 17,
            Self::QuotaExceeded { .. } => 18,
            Self::PermissionDenied(_) => 19,
            Self::InvalidArgument(_) => 20,
            Self::ExternalPinMismatch { .. } => 21,
            Self::ExternalStore(_) => 22,
            Self::CorruptLog(_) => 23,
            Self::Wire(_) => 24,
            Self::Blob(_) => 25,
            Self::Io(_) => 26,
            Self::NotLeader { .. } => 27,
            Self::TenantMismatch { .. } => 28,
            Self::Remote { code, .. } => *code,
        }
    }
}

impl fmt::Display for VolumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchVolume(v) => write!(f, "no such volume: {v}"),
            Self::VolumeAlreadyExists(v) => write!(f, "volume already exists: {v}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::AlreadyExists(msg) => write!(f, "already exists: {msg}"),
            Self::NotDir(ino) => write!(f, "inode {ino} is not a directory"),
            Self::IsDir(ino) => write!(f, "inode {ino} is a directory"),
            Self::NotEmpty(ino) => write!(f, "directory inode {ino} is not empty"),
            Self::LoopDetected { src, dst_parent } => {
                write!(
                    f,
                    "rename would create directory cycle: src={src}, dst_parent={dst_parent}"
                )
            }
            Self::StaleSession(sid) => write!(f, "stale or unknown session: {sid}"),
            Self::StalePlacementEpoch { current, offered } => write!(
                f,
                "stale placement epoch: offered {}, current {}",
                offered.0, current.0
            ),
            Self::StaleLeaseEpoch {
                inode,
                expected,
                provided,
            } => write!(
                f,
                "stale lease epoch for inode {inode}: provided {provided}, expected {expected:?}"
            ),
            Self::ExtentVersionConflict {
                inode,
                file_offset,
                expected,
                actual,
            } => write!(
                f,
                "extent version conflict on inode {inode} at offset {file_offset}: expected {expected}, actual {actual}"
            ),
            Self::LeasePendingRecall {
                inode,
                holder_job_id,
            } => write!(
                f,
                "file lease recall pending on inode {inode} held by job ({}, {})",
                holder_job_id.shard, holder_job_id.sequence
            ),
            Self::DirLeasePendingRecall {
                dir_inode,
                holder_job_id,
            } => write!(
                f,
                "directory lease recall pending on inode {dir_inode} held by job ({}, {})",
                holder_job_id.shard, holder_job_id.sequence
            ),
            Self::QuiescePending { pending_holders } => write!(
                f,
                "snapshot quiesce pending {} active lease holder(s)",
                pending_holders.len()
            ),
            Self::QuiesceInProgress(vol) => {
                write!(f, "volume {vol} is currently quiescing for a snapshot")
            }
            Self::ExclusiveLeaseRequired(ino) => write!(
                f,
                "writable shared mapping on inode {ino} requires an exclusive lease"
            ),
            Self::QuotaExceeded { kind, used, limit } => {
                write!(f, "{kind:?} quota exceeded: {used} > {limit}")
            }
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::ExternalPinMismatch {
                bucket,
                key,
                expected,
                actual,
            } => write!(
                f,
                "external object pin mismatch for {bucket}/{key}: expected {expected}, actual {actual:?}"
            ),
            Self::ExternalStore(msg) => write!(f, "external object store error: {msg}"),
            Self::CorruptLog(msg) => write!(f, "corrupt volume log: {msg}"),
            Self::Wire(err) => write!(f, "wire error: {err}"),
            Self::Blob(err) => write!(f, "blob error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::NotLeader { leader_hint, term } => match leader_hint {
                Some(hint) => write!(
                    f,
                    "not volume log leader at term {} (leader hint: {hint})",
                    term.0
                ),
                None => write!(f, "not volume log leader at term {}", term.0),
            },
            Self::TenantMismatch {
                volume_id,
                caller_tenant,
            } => write!(
                f,
                "tenant {caller_tenant} is not authorized to access volume {volume_id}"
            ),
            Self::Remote { code, message } => {
                write!(f, "remote volume error (code {code}): {message}")
            }
        }
    }
}

impl std::error::Error for VolumeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wire(err) => Some(err),
            Self::Blob(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<WireError> for VolumeError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl From<BlobError> for VolumeError {
    fn from(err: BlobError) -> Self {
        Self::Blob(err)
    }
}

impl From<io::Error> for VolumeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
