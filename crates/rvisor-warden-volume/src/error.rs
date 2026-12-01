//! Error types for the warden shared-volume client (`rvisor-warden-volume`).

use core::fmt;

use rvisor_protocol::{JobId, PlacementEpoch, WireError};
use rvisor_ring::RingError;

use crate::proto::{
    ExtentVersion, InodeId, LeaseEpoch, OpenHandle, SessionId, VolumeId, WireVolumeError,
};

/// Wire error code discriminants shared with `rvisor-infra-volume`.
pub mod wire_code {
    pub const NO_SUCH_VOLUME: u16 = 1;
    pub const VOLUME_ALREADY_EXISTS: u16 = 2;
    pub const NOT_FOUND: u16 = 3;
    pub const ALREADY_EXISTS: u16 = 4;
    pub const NOT_DIR: u16 = 5;
    pub const IS_DIR: u16 = 6;
    pub const NOT_EMPTY: u16 = 7;
    pub const LOOP_DETECTED: u16 = 8;
    pub const STALE_SESSION: u16 = 9;
    pub const STALE_PLACEMENT_EPOCH: u16 = 10;
    pub const STALE_LEASE_EPOCH: u16 = 11;
    pub const EXTENT_VERSION_CONFLICT: u16 = 12;
    pub const LEASE_PENDING_RECALL: u16 = 13;
    pub const DIR_LEASE_PENDING_RECALL: u16 = 14;
    pub const QUIESCE_PENDING: u16 = 15;
    pub const QUIESCE_IN_PROGRESS: u16 = 16;
    pub const EXCLUSIVE_LEASE_REQUIRED: u16 = 17;
    pub const QUOTA_EXCEEDED: u16 = 18;
    pub const PERMISSION_DENIED: u16 = 19;
    pub const INVALID_ARGUMENT: u16 = 20;
    pub const EXTERNAL_PIN_MISMATCH: u16 = 21;
    pub const EXTERNAL_STORE: u16 = 22;
    pub const CORRUPT_LOG: u16 = 23;
    pub const WIRE: u16 = 24;
    pub const BLOB: u16 = 25;
    pub const IO: u16 = 26;
    pub const NOT_LEADER: u16 = 27;
}

/// Errors produced by `rvisor-warden-volume` transport, session, caching, locking, and mount
/// operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeClientError {
    /// Referenced volume does not exist.
    NoSuchVolume(VolumeId),
    /// Target inode or directory entry does not exist.
    NotFound(String),
    /// Target directory entry already exists.
    AlreadyExists(String),
    /// Expected a directory inode, found a non-directory.
    NotDir(InodeId),
    /// Expected a non-directory inode, found a directory.
    IsDir(InodeId),
    /// Directory is not empty and cannot be removed or replaced.
    NotEmpty(InodeId),
    /// Rename would create a cycle in the directory hierarchy.
    LoopDetected { src: InodeId, dst_parent: InodeId },
    /// Writable shared memory mapping (`MAP_SHARED | PROT_WRITE`) refused because the sandbox
    /// does not hold an active exclusive lease on the target file.
    SharedMmapRefused,
    /// Active metadata session was closed or superseded by a higher placement epoch.
    StaleSession(SessionId),
    /// Session open carried a placement epoch older than the currently active session.
    StalePlacementEpoch {
        current: PlacementEpoch,
        offered: PlacementEpoch,
    },
    /// Publish, lock handover, or batch flush carried a stale or revoked lease epoch.
    StaleLeaseEpoch {
        inode: InodeId,
        expected: Option<LeaseEpoch>,
        provided: LeaseEpoch,
    },
    /// Conditional publish failed because an extent's version changed underneath unpublished
    /// dirty data (for example after a clone or post-revocation conflict).
    ExtentVersionConflict {
        inode: InodeId,
        file_offset: u64,
        expected: ExtentVersion,
        actual: ExtentVersion,
    },
    /// Operation cannot proceed yet because a conflicting file lease is being recalled.
    LeasePendingRecall {
        inode: InodeId,
        holder_job_id: JobId,
    },
    /// Operation cannot proceed yet because a conflicting directory lease is being recalled.
    DirLeasePendingRecall {
        dir_inode: InodeId,
        holder_job_id: JobId,
    },
    /// Local lease was revoked before the operation completed.
    LeaseRevoked { inode: InodeId },
    /// Operation requires an active lease on the target inode.
    LeaseRequired { inode: InodeId },
    /// Advisory byte-range lock request conflicted with another owner's lock.
    LockContended { inode: InodeId },
    /// Volume byte or inode quota exceeded.
    QuotaExceeded(String),
    /// Caller lacks permission for the requested volume or inode operation.
    PermissionDenied(String),
    /// Caller supplied an invalid argument or unaligned range.
    InvalidArgument(String),
    /// Operation is not supported by the current volume protocol or mount configuration.
    Unsupported(String),
    /// Local VFS or client mapping state became inconsistent.
    InconsistentState(String),
    /// Open file handle is unknown or already closed.
    InvalidHandle(OpenHandle),
    /// Transport connection to the volume relay or service was lost.
    Disconnected(String),
    /// Transport or ring operation timed out.
    Timeout,
    /// Blob upload or read failed.
    BlobIo(String),
    /// Pinned external bucket object changed underneath a lazy read.
    ExternalPinMismatch(String),
    /// Transport returned a response variant that did not match the issued request.
    UnexpectedResponse(&'static str),
    /// Wire frame encoding or decoding failed.
    Wire(WireError),
    /// Shared-memory ring transport error.
    Ring(String),
    /// Remote volume replica is not currently the consensus leader.
    NotLeader(String),
    /// Structured remote error returned by the volume metadata service.
    Remote { code: u16, message: String },
}

impl VolumeClientError {
    /// Returns `true` if this error indicates a transient session or relay loss that can be
    /// recovered by opening a new session and retrying the RPC with the same sequence number.
    pub const fn is_transient_disconnect(&self) -> bool {
        matches!(self, Self::Disconnected(_) | Self::StaleSession(_))
    }

    /// Returns `true` if the remote volume replica reported it is not the consensus leader.
    pub const fn is_not_leader(&self) -> bool {
        matches!(self, Self::NotLeader(_))
    }

    /// Returns `true` if the error indicates a stale or revoked lease epoch.
    pub const fn is_stale_lease_epoch(&self) -> bool {
        matches!(
            self,
            Self::StaleLeaseEpoch { .. } | Self::LeaseRevoked { .. }
        )
    }

    /// Returns `true` if the error indicates an extent base-version mismatch.
    pub const fn is_extent_version_conflict(&self) -> bool {
        matches!(self, Self::ExtentVersionConflict { .. })
    }

    /// Returns `true` if the service is waiting on a conflicting lease recall.
    pub const fn is_pending_recall(&self) -> bool {
        matches!(
            self,
            Self::LeasePendingRecall { .. } | Self::DirLeasePendingRecall { .. }
        )
    }

    /// Returns `true` if a first-attempt `AcquireLease` or `AcquireDirLease` RPC ending in this
    /// error leaves the outcome unknown (the service may have granted the lease and
    /// `VolumeSession` will not replay the request with the same sequence number).
    ///
    /// `Disconnected` and `StaleSession` return `false` here because `VolumeSession` either
    /// retries them (and reports the prior disconnect so any non-grant final outcome records a
    /// possible orphan) or leaves the request in `pending_unacked` so
    /// `has_held_or_pending_lease()` keeps polling until `reconnect()` replays it.
    pub(crate) const fn acquire_may_have_been_applied(&self) -> bool {
        match self {
            Self::Timeout
            | Self::UnexpectedResponse(_)
            | Self::Wire(_)
            | Self::Ring(_)
            | Self::BlobIo(_)
            | Self::NotLeader(_)
            | Self::InvalidArgument(_) => true,
            Self::Remote {
                code:
                    wire_code::NO_SUCH_VOLUME
                    | wire_code::VOLUME_ALREADY_EXISTS
                    | wire_code::QUIESCE_PENDING
                    | wire_code::QUIESCE_IN_PROGRESS
                    | wire_code::EXTERNAL_STORE,
                ..
            } => false,
            Self::Remote { .. } => true,
            Self::Disconnected(_)
            | Self::StaleSession(_)
            | Self::NoSuchVolume(_)
            | Self::NotFound(_)
            | Self::AlreadyExists(_)
            | Self::NotDir(_)
            | Self::IsDir(_)
            | Self::NotEmpty(_)
            | Self::LoopDetected { .. }
            | Self::SharedMmapRefused
            | Self::StalePlacementEpoch { .. }
            | Self::StaleLeaseEpoch { .. }
            | Self::ExtentVersionConflict { .. }
            | Self::LeasePendingRecall { .. }
            | Self::DirLeasePendingRecall { .. }
            | Self::LeaseRevoked { .. }
            | Self::LeaseRequired { .. }
            | Self::LockContended { .. }
            | Self::QuotaExceeded(_)
            | Self::PermissionDenied(_)
            | Self::Unsupported(_)
            | Self::InvalidHandle(_)
            | Self::ExternalPinMismatch(_)
            | Self::InconsistentState(_) => false,
        }
    }

    /// Convert a structured wire error code + message from the remote service into a typed
    /// [`VolumeClientError`].
    pub fn from_wire_error(err: WireVolumeError) -> Self {
        match err.code {
            wire_code::NO_SUCH_VOLUME => {
                let vol_id = err
                    .message
                    .rsplit(|c: char| !c.is_ascii_digit())
                    .find(|s| !s.is_empty())
                    .and_then(|s| s.parse::<VolumeId>().ok())
                    .unwrap_or(0);
                Self::NoSuchVolume(vol_id)
            }
            wire_code::NOT_FOUND => Self::NotFound(err.message),
            wire_code::ALREADY_EXISTS => Self::AlreadyExists(err.message),
            wire_code::NOT_DIR => Self::NotDir(0),
            wire_code::IS_DIR => Self::IsDir(0),
            wire_code::NOT_EMPTY => Self::NotEmpty(0),
            wire_code::LOOP_DETECTED => Self::LoopDetected {
                src: 0,
                dst_parent: 0,
            },
            wire_code::STALE_SESSION => Self::StaleSession(0),
            wire_code::STALE_PLACEMENT_EPOCH => Self::StalePlacementEpoch {
                current: PlacementEpoch(0),
                offered: PlacementEpoch(0),
            },
            wire_code::STALE_LEASE_EPOCH => Self::StaleLeaseEpoch {
                inode: 0,
                expected: None,
                provided: 0,
            },
            wire_code::EXTENT_VERSION_CONFLICT => Self::ExtentVersionConflict {
                inode: 0,
                file_offset: 0,
                expected: 0,
                actual: 0,
            },
            wire_code::LEASE_PENDING_RECALL => Self::LeasePendingRecall {
                inode: 0,
                holder_job_id: JobId::ZERO,
            },
            wire_code::DIR_LEASE_PENDING_RECALL => Self::DirLeasePendingRecall {
                dir_inode: 0,
                holder_job_id: JobId::ZERO,
            },
            wire_code::EXCLUSIVE_LEASE_REQUIRED => Self::SharedMmapRefused,
            wire_code::QUOTA_EXCEEDED => Self::QuotaExceeded(err.message),
            wire_code::PERMISSION_DENIED => Self::PermissionDenied(err.message),
            wire_code::INVALID_ARGUMENT => Self::InvalidArgument(err.message),
            wire_code::EXTERNAL_PIN_MISMATCH => Self::ExternalPinMismatch(err.message),
            wire_code::BLOB => Self::BlobIo(err.message),
            wire_code::NOT_LEADER => Self::NotLeader(err.message),
            code => Self::Remote {
                code,
                message: err.message,
            },
        }
    }

    /// Encode this error as a [`WireVolumeError`] suitable for wire transport framing.
    pub fn to_wire_error(&self) -> WireVolumeError {
        let code = match self {
            Self::NoSuchVolume(_) => wire_code::NO_SUCH_VOLUME,
            Self::NotFound(_) => wire_code::NOT_FOUND,
            Self::AlreadyExists(_) => wire_code::ALREADY_EXISTS,
            Self::NotDir(_) => wire_code::NOT_DIR,
            Self::IsDir(_) => wire_code::IS_DIR,
            Self::NotEmpty(_) => wire_code::NOT_EMPTY,
            Self::LoopDetected { .. } => wire_code::LOOP_DETECTED,
            Self::SharedMmapRefused => wire_code::EXCLUSIVE_LEASE_REQUIRED,
            Self::StaleSession(_) => wire_code::STALE_SESSION,
            Self::StalePlacementEpoch { .. } => wire_code::STALE_PLACEMENT_EPOCH,
            Self::StaleLeaseEpoch { .. } | Self::LeaseRevoked { .. } => {
                wire_code::STALE_LEASE_EPOCH
            }
            Self::ExtentVersionConflict { .. } => wire_code::EXTENT_VERSION_CONFLICT,
            Self::LeasePendingRecall { .. } => wire_code::LEASE_PENDING_RECALL,
            Self::DirLeasePendingRecall { .. } => wire_code::DIR_LEASE_PENDING_RECALL,
            Self::LeaseRequired { .. } => wire_code::EXCLUSIVE_LEASE_REQUIRED,
            Self::LockContended { .. } => wire_code::INVALID_ARGUMENT,
            Self::QuotaExceeded(_) => wire_code::QUOTA_EXCEEDED,
            Self::PermissionDenied(_) => wire_code::PERMISSION_DENIED,
            Self::InvalidArgument(_) | Self::InvalidHandle(_) | Self::Unsupported(_) => {
                wire_code::INVALID_ARGUMENT
            }
            Self::ExternalPinMismatch(_) => wire_code::EXTERNAL_PIN_MISMATCH,
            Self::BlobIo(_) => wire_code::BLOB,
            Self::Wire(_) | Self::UnexpectedResponse(_) => wire_code::WIRE,
            Self::Disconnected(_) | Self::Timeout | Self::Ring(_) | Self::InconsistentState(_) => {
                wire_code::IO
            }
            Self::NotLeader(_) => wire_code::NOT_LEADER,
            Self::Remote { code, .. } => *code,
        };
        WireVolumeError {
            code,
            message: self.to_string(),
        }
    }
}

impl From<WireError> for VolumeClientError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl From<RingError> for VolumeClientError {
    fn from(err: RingError) -> Self {
        match err {
            RingError::Closed => Self::Disconnected("ring peer closed".into()),
            RingError::TimedOut => Self::Timeout,
            other => Self::Ring(other.to_string()),
        }
    }
}

impl fmt::Display for VolumeClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSuchVolume(id) => write!(f, "no such volume {id}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::AlreadyExists(msg) => write!(f, "already exists: {msg}"),
            Self::NotDir(ino) => write!(f, "inode {ino} is not a directory"),
            Self::IsDir(ino) => write!(f, "inode {ino} is a directory"),
            Self::NotEmpty(ino) => write!(f, "directory inode {ino} is not empty"),
            Self::LoopDetected { src, dst_parent } => {
                write!(f, "rename loop detected: src={src} dst_parent={dst_parent}")
            }
            Self::SharedMmapRefused => {
                f.write_str("writable shared mapping refused: exclusive lease required")
            }
            Self::StaleSession(sid) => write!(f, "stale session {sid}"),
            Self::StalePlacementEpoch { current, offered } => write!(
                f,
                "stale placement epoch: offered {} < current {}",
                offered.0, current.0
            ),
            Self::StaleLeaseEpoch {
                inode,
                expected,
                provided,
            } => write!(
                f,
                "stale lease epoch on inode {inode}: provided {provided}, expected {expected:?}"
            ),
            Self::ExtentVersionConflict {
                inode,
                file_offset,
                expected,
                actual,
            } => write!(
                f,
                "extent version conflict on inode {inode} offset {file_offset}: expected {expected}, actual {actual}"
            ),
            Self::LeasePendingRecall {
                inode,
                holder_job_id,
            } => write!(
                f,
                "file lease on inode {inode} pending recall from job ({}:{})",
                holder_job_id.shard, holder_job_id.sequence
            ),
            Self::DirLeasePendingRecall {
                dir_inode,
                holder_job_id,
            } => write!(
                f,
                "directory lease on inode {dir_inode} pending recall from job ({}:{})",
                holder_job_id.shard, holder_job_id.sequence
            ),
            Self::LeaseRevoked { inode } => write!(f, "lease revoked on inode {inode}"),
            Self::LeaseRequired { inode } => write!(f, "active lease required on inode {inode}"),
            Self::LockContended { inode } => {
                write!(f, "byte-range lock contended on inode {inode}")
            }
            Self::QuotaExceeded(msg) => write!(f, "quota exceeded: {msg}"),
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
            Self::InconsistentState(msg) => write!(f, "inconsistent state: {msg}"),
            Self::InvalidHandle(h) => write!(f, "invalid or closed open handle {h}"),
            Self::Disconnected(msg) => write!(f, "volume transport disconnected: {msg}"),
            Self::Timeout => f.write_str("volume transport operation timed out"),
            Self::BlobIo(msg) => write!(f, "blob I/O error: {msg}"),
            Self::ExternalPinMismatch(msg) => write!(f, "external pin mismatch: {msg}"),
            Self::UnexpectedResponse(expected) => {
                write!(f, "unexpected volume RPC response (expected {expected})")
            }
            Self::Wire(err) => write!(f, "volume wire error: {err}"),
            Self::Ring(msg) => write!(f, "volume ring error: {msg}"),
            Self::NotLeader(msg) => write!(f, "volume replica is not leader: {msg}"),
            Self::Remote { code, message } => write!(f, "remote volume error ({code}): {message}"),
        }
    }
}

impl std::error::Error for VolumeClientError {}
