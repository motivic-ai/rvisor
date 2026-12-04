//! Versioned binary wire protocol types and codec for `rvisor-warden-volume`.
//!
//! Wire-compatible with `rvisor-infra-volume` (`"RVVM"` frame magic, protocol
//! version negotiation across `[MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION]`),
//! self-contained with zero dependencies beyond `rvisor-protocol`.

use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch, TenantId, WireError};

/// Fixed 4-byte wire frame magic for volume metadata RPCs (`"RVVM"`).
pub const VOLUME_FRAME_MAGIC: [u8; 4] = *b"RVVM";

/// Current volume wire protocol version.
pub const VOLUME_PROTO_VERSION: u16 = 6;

/// Oldest volume wire protocol version accepted by this build.
pub const MIN_VOLUME_PROTO_VERSION: u16 = 6;

/// Maximum permitted wire frame payload size (16 MiB).
pub const MAX_VOLUME_FRAME_LEN: u32 = 16 * 1024 * 1024;

/// Required extent alignment granularity in bytes (4 KiB).
pub const EXTENT_ALIGN: u64 = 4096;

/// Fixed root directory inode identifier in every volume.
pub const ROOT_INODE: InodeId = 1;

/// Maximum single string length in wire messages (64 KiB).
const MAX_WIRE_STRING_LEN: usize = 64 * 1024;

/// Maximum list item count per decoded vector (guards against unbounded allocation).
const MAX_WIRE_VEC_LEN: usize = 1_000_000;

/// Unique volume identifier.
pub type VolumeId = u64;

/// Active metadata session identifier.
pub type SessionId = u64;

/// Volume-local inode identifier.
pub type InodeId = u64;

/// Monotonic file lease epoch.
pub type LeaseEpoch = u64;

/// Monotonic directory lease epoch.
pub type DirLeaseEpoch = u64;

/// Per-extent monotonic version counter.
pub type ExtentVersion = u64;

/// Client-local open file handle returned by `SharedVolumeMount::open`.
pub type OpenHandle = u64;

/// Opaque lock owner identifier supplied by warden VFS (supports POSIX process-owned
/// locks and OFD/flock locks).
pub type LockOwner = u64;

/// Returns `true` if `version` is within `[MIN_VOLUME_PROTO_VERSION, VOLUME_PROTO_VERSION]`.
pub const fn is_supported_volume_version(version: u16) -> bool {
    version >= MIN_VOLUME_PROTO_VERSION && version <= VOLUME_PROTO_VERSION
}

/// Negotiate the highest mutually supported volume protocol version with a peer advertising
/// `[peer_min, peer_max]`.
pub const fn negotiate_volume_version(peer_min: u16, peer_max: u16) -> Option<u16> {
    if peer_min > peer_max {
        return None;
    }
    let low = if peer_min > MIN_VOLUME_PROTO_VERSION {
        peer_min
    } else {
        MIN_VOLUME_PROTO_VERSION
    };
    let high = if peer_max < VOLUME_PROTO_VERSION {
        peer_max
    } else {
        VOLUME_PROTO_VERSION
    };
    if low <= high { Some(high) } else { None }
}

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
        tenant_id: TenantId,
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
}

/// Fixed 20-byte binary frame header preceding every [`VolumeMessage`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VolumeFrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl VolumeFrameHeader {
    pub const WIRE_LEN: usize = 20;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&VOLUME_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().expect("4 bytes");
        if magic != VOLUME_FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if !is_supported_volume_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let payload_len = u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
        if payload_len > MAX_VOLUME_FRAME_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_VOLUME_FRAME_LEN,
            });
        }
        Ok(Self {
            version,
            msg_type: u16::from_le_bytes([bytes[6], bytes[7]]),
            payload_len,
            correlation_id: u64::from_le_bytes(bytes[12..20].try_into().expect("8 bytes")),
        })
    }
}

const MSG_HELLO: u16 = 1;
const MSG_HELLO_ACK: u16 = 2;
const MSG_REQUEST: u16 = 3;
const MSG_RESPONSE: u16 = 4;
const MSG_RECALL: u16 = 5;

/// Top-level framed wire protocol message exchanged over the volume relay ring.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeMessage {
    Hello { min_version: u16, max_version: u16 },
    HelloAck { negotiated_version: u16 },
    Request(VolumeRequestEnvelope),
    Response(Result<VolumeResponse, WireVolumeError>),
    Recall(RecallNotice),
}

impl VolumeMessage {
    /// Encode this message as a complete framed packet at [`VOLUME_PROTO_VERSION`].
    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        self.encode_frame_version(VOLUME_PROTO_VERSION, correlation_id)
    }

    /// Encode this message as a framed packet at an explicit supported protocol `version`.
    pub fn encode_frame_version(
        &self,
        version: u16,
        correlation_id: u64,
    ) -> Result<Vec<u8>, WireError> {
        if !is_supported_volume_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut w = BinWriter::new();
        let msg_type = match self {
            Self::Hello {
                min_version,
                max_version,
            } => {
                w.put_u16(*min_version);
                w.put_u16(*max_version);
                MSG_HELLO
            }
            Self::HelloAck { negotiated_version } => {
                w.put_u16(*negotiated_version);
                MSG_HELLO_ACK
            }
            Self::Request(env) => {
                encode_request_envelope(&mut w, env)?;
                MSG_REQUEST
            }
            Self::Response(res) => {
                match res {
                    Ok(resp) => {
                        w.put_u8(0);
                        encode_response(&mut w, resp)?;
                    }
                    Err(err) => {
                        w.put_u8(1);
                        w.put_u16(err.code);
                        w.put_str(&err.message)?;
                    }
                }
                MSG_RESPONSE
            }
            Self::Recall(notice) => {
                encode_recall_notice(&mut w, notice);
                MSG_RECALL
            }
        };

        let payload = w.into_vec();
        let payload_len = u32::try_from(payload.len()).map_err(|_| WireError::FrameTooLarge {
            len: u32::MAX,
            max: MAX_VOLUME_FRAME_LEN,
        })?;
        if payload_len > MAX_VOLUME_FRAME_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_VOLUME_FRAME_LEN,
            });
        }
        let header = VolumeFrameHeader {
            version,
            msg_type,
            payload_len,
            correlation_id,
        };
        let mut out = Vec::with_capacity(VolumeFrameHeader::WIRE_LEN + payload.len());
        out.extend_from_slice(&header.encode());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// Decode a complete framed wire packet, returning `(header, message)`.
    pub fn decode_frame(bytes: &[u8]) -> Result<(VolumeFrameHeader, Self), WireError> {
        let header = VolumeFrameHeader::decode(bytes)?;
        let expected_total = VolumeFrameHeader::WIRE_LEN + header.payload_len as usize;
        if bytes.len() < expected_total {
            return Err(WireError::BufferTooShort {
                expected: expected_total,
                actual: bytes.len(),
            });
        }
        if bytes.len() > expected_total {
            return Err(WireError::TrailingBytes(bytes.len() - expected_total));
        }
        let msg =
            Self::decode_payload(header, &bytes[VolumeFrameHeader::WIRE_LEN..expected_total])?;
        Ok((header, msg))
    }

    /// Decode a payload slice given its already-parsed [`VolumeFrameHeader`].
    pub fn decode_payload(header: VolumeFrameHeader, payload: &[u8]) -> Result<Self, WireError> {
        let mut r = BinReader::new(payload);
        let msg = match header.msg_type {
            MSG_HELLO => Self::Hello {
                min_version: r.get_u16()?,
                max_version: r.get_u16()?,
            },
            MSG_HELLO_ACK => Self::HelloAck {
                negotiated_version: r.get_u16()?,
            },
            MSG_REQUEST => Self::Request(decode_request_envelope(&mut r)?),
            MSG_RESPONSE => match r.get_u8()? {
                0 => Self::Response(Ok(decode_response(&mut r)?)),
                1 => {
                    let code = r.get_u16()?;
                    let message = r.get_string()?;
                    Self::Response(Err(WireVolumeError { code, message }))
                }
                other => {
                    return Err(WireError::InvalidDiscriminant {
                        field: "response_status",
                        value: u64::from(other),
                    });
                }
            },
            MSG_RECALL => Self::Recall(decode_recall_notice(&mut r)?),
            other => {
                return Err(WireError::InvalidDiscriminant {
                    field: "volume_frame.msg_type",
                    value: u64::from(other),
                });
            }
        };
        r.finish()?;
        Ok(msg)
    }
}

// ---------------------------------------------------------------------------
// Bounded binary writer / reader helpers (also reused by snapshot.rs)
// ---------------------------------------------------------------------------

pub(crate) struct BinWriter {
    buf: Vec<u8>,
}

impl BinWriter {
    pub(crate) fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    pub(crate) fn put_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub(crate) fn put_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub(crate) fn put_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn put_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn put_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn put_opt_u32(&mut self, v: Option<u32>) {
        match v {
            None => self.put_u8(0),
            Some(x) => {
                self.put_u8(1);
                self.put_u32(x);
            }
        }
    }

    pub(crate) fn put_opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.put_u8(0),
            Some(x) => {
                self.put_u8(1);
                self.put_u64(x);
            }
        }
    }

    pub(crate) fn put_bytes(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        let len = u32::try_from(bytes.len()).map_err(|_| WireError::InvalidField("bytes_len"))?;
        self.put_u32(len);
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    pub(crate) fn put_str(&mut self, s: &str) -> Result<(), WireError> {
        if s.len() > MAX_WIRE_STRING_LEN {
            return Err(WireError::InvalidField("string exceeds wire max length"));
        }
        let len = u32::try_from(s.len()).map_err(|_| WireError::InvalidField("string_len"))?;
        self.put_u32(len);
        self.buf.extend_from_slice(s.as_bytes());
        Ok(())
    }

    pub(crate) fn put_len(&mut self, len: usize) -> Result<(), WireError> {
        if len > MAX_WIRE_VEC_LEN {
            return Err(WireError::InvalidField("vector length exceeds wire limit"));
        }
        let len_u32 = u32::try_from(len).map_err(|_| WireError::InvalidField("vec_len"))?;
        self.put_u32(len_u32);
        Ok(())
    }

    pub(crate) fn put_blob_id(&mut self, id: &BlobId) {
        self.buf.extend_from_slice(&id.to_bytes());
    }

    pub(crate) fn put_job_id(&mut self, id: JobId) {
        self.buf.extend_from_slice(&id.to_le_bytes());
    }

    pub(crate) fn put_u64_pairs(&mut self, pairs: &[(u64, u64)]) -> Result<(), WireError> {
        self.put_len(pairs.len())?;
        for &(a, b) in pairs {
            self.put_u64(a);
            self.put_u64(b);
        }
        Ok(())
    }
}

pub(crate) struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub(crate) fn finish(&self) -> Result<(), WireError> {
        if self.pos != self.buf.len() {
            return Err(WireError::TrailingBytes(self.buf.len() - self.pos));
        }
        Ok(())
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(WireError::InvalidField("wire cursor overflow"))?;
        if end > self.buf.len() {
            return Err(WireError::BufferTooShort {
                expected: end,
                actual: self.buf.len(),
            });
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub(crate) fn get_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn get_bool(&mut self) -> Result<bool, WireError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(WireError::InvalidDiscriminant {
                field: "bool",
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }

    pub(crate) fn get_u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    pub(crate) fn get_u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }

    pub(crate) fn get_opt_u32(&mut self) -> Result<Option<u32>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_u32()?)),
            v => Err(WireError::InvalidDiscriminant {
                field: "option_u32",
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_opt_u64(&mut self) -> Result<Option<u64>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_u64()?)),
            v => Err(WireError::InvalidDiscriminant {
                field: "option_u64",
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_bytes(&mut self, max_len: usize) -> Result<Vec<u8>, WireError> {
        let len = self.get_u32()? as usize;
        if len > max_len {
            return Err(WireError::InvalidField(
                "byte slice exceeds wire max length",
            ));
        }
        Ok(self.take(len)?.to_vec())
    }

    pub(crate) fn get_string(&mut self) -> Result<String, WireError> {
        let len = self.get_u32()? as usize;
        if len > MAX_WIRE_STRING_LEN {
            return Err(WireError::InvalidField("string exceeds wire max length"));
        }
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| WireError::InvalidField("invalid UTF-8 string"))
    }

    pub(crate) fn get_len(&mut self, min_item_bytes: usize) -> Result<usize, WireError> {
        let len = self.get_u32()? as usize;
        if len > MAX_WIRE_VEC_LEN {
            return Err(WireError::InvalidField("vector length exceeds wire limit"));
        }
        if min_item_bytes > 0 && len > self.remaining() / min_item_bytes {
            return Err(WireError::BufferTooShort {
                expected: self.pos.saturating_add(len.saturating_mul(min_item_bytes)),
                actual: self.buf.len(),
            });
        }
        Ok(len)
    }

    pub(crate) fn get_blob_id(&mut self) -> Result<BlobId, WireError> {
        let arr: [u8; BlobId::WIRE_LEN] = self
            .take(BlobId::WIRE_LEN)?
            .try_into()
            .expect("BlobId bytes");
        Ok(BlobId::from_bytes(arr))
    }

    pub(crate) fn get_job_id(&mut self) -> Result<JobId, WireError> {
        let arr: [u8; JobId::WIRE_LEN] =
            self.take(JobId::WIRE_LEN)?.try_into().expect("JobId bytes");
        Ok(JobId::from_le_bytes(arr))
    }

    pub(crate) fn get_u64_pairs(&mut self) -> Result<Vec<(u64, u64)>, WireError> {
        let n = self.get_len(16)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push((self.get_u64()?, self.get_u64()?));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Domain wire encoders & decoders
// ---------------------------------------------------------------------------

fn encode_external_pin(w: &mut BinWriter, pin: &ExternalPin) -> Result<(), WireError> {
    match pin {
        ExternalPin::VersionId(s) => {
            w.put_u8(1);
            w.put_str(s)?;
        }
        ExternalPin::ETag(s) => {
            w.put_u8(2);
            w.put_str(s)?;
        }
    }
    Ok(())
}

fn decode_external_pin(r: &mut BinReader<'_>) -> Result<ExternalPin, WireError> {
    match r.get_u8()? {
        1 => Ok(ExternalPin::VersionId(r.get_string()?)),
        2 => Ok(ExternalPin::ETag(r.get_string()?)),
        v => Err(WireError::InvalidDiscriminant {
            field: "external_pin",
            value: u64::from(v),
        }),
    }
}

fn encode_external_ref(w: &mut BinWriter, ext: &ExternalExtentRef) -> Result<(), WireError> {
    w.put_u64(ext.grant_id);
    w.put_str(&ext.bucket)?;
    w.put_str(&ext.key)?;
    encode_external_pin(w, &ext.pin)?;
    w.put_u64(ext.offset);
    w.put_u64(ext.len);
    Ok(())
}

fn decode_external_ref(r: &mut BinReader<'_>) -> Result<ExternalExtentRef, WireError> {
    Ok(ExternalExtentRef {
        grant_id: r.get_u64()?,
        bucket: r.get_string()?,
        key: r.get_string()?,
        pin: decode_external_pin(r)?,
        offset: r.get_u64()?,
        len: r.get_u64()?,
    })
}

fn encode_extent_backing(w: &mut BinWriter, backing: &ExtentBacking) -> Result<(), WireError> {
    match backing {
        ExtentBacking::Blob(slice) => {
            w.put_u8(1);
            w.put_blob_id(&slice.blob_id);
            w.put_u32(slice.offset);
            w.put_u32(slice.len);
        }
        ExtentBacking::External(ext) => {
            w.put_u8(2);
            encode_external_ref(w, ext)?;
        }
    }
    Ok(())
}

fn decode_extent_backing(r: &mut BinReader<'_>) -> Result<ExtentBacking, WireError> {
    match r.get_u8()? {
        1 => Ok(ExtentBacking::Blob(BlobSlice {
            blob_id: r.get_blob_id()?,
            offset: r.get_u32()?,
            len: r.get_u32()?,
        })),
        2 => Ok(ExtentBacking::External(decode_external_ref(r)?)),
        v => Err(WireError::InvalidDiscriminant {
            field: "extent_backing",
            value: u64::from(v),
        }),
    }
}

fn encode_extent(w: &mut BinWriter, ext: &Extent) -> Result<(), WireError> {
    w.put_u64(ext.file_offset);
    w.put_u64(ext.len);
    encode_extent_backing(w, &ext.backing)?;
    w.put_u64(ext.version);
    Ok(())
}

fn decode_extent(r: &mut BinReader<'_>) -> Result<Extent, WireError> {
    Ok(Extent {
        file_offset: r.get_u64()?,
        len: r.get_u64()?,
        backing: decode_extent_backing(r)?,
        version: r.get_u64()?,
    })
}

pub(crate) fn encode_extent_delta(w: &mut BinWriter, delta: &ExtentDelta) -> Result<(), WireError> {
    w.put_u64(delta.file_offset);
    w.put_u64(delta.len);
    encode_extent_backing(w, &delta.backing)?;
    Ok(())
}

pub(crate) fn decode_extent_delta(r: &mut BinReader<'_>) -> Result<ExtentDelta, WireError> {
    Ok(ExtentDelta {
        file_offset: r.get_u64()?,
        len: r.get_u64()?,
        backing: decode_extent_backing(r)?,
    })
}

fn encode_held_lease(w: &mut BinWriter, lease: &HeldLease) {
    match *lease {
        HeldLease::File { inode, mode, epoch } => {
            w.put_u8(1);
            w.put_u64(inode);
            w.put_u8(mode as u8);
            w.put_u64(epoch);
        }
        HeldLease::Dir { dir_inode, epoch } => {
            w.put_u8(2);
            w.put_u64(dir_inode);
            w.put_u64(epoch);
        }
    }
}

fn decode_held_lease(r: &mut BinReader<'_>) -> Result<HeldLease, WireError> {
    match r.get_u8()? {
        1 => Ok(HeldLease::File {
            inode: r.get_u64()?,
            mode: LeaseMode::from_u8(r.get_u8()?)?,
            epoch: r.get_u64()?,
        }),
        2 => Ok(HeldLease::Dir {
            dir_inode: r.get_u64()?,
            epoch: r.get_u64()?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "held_lease",
            value: u64::from(v),
        }),
    }
}

pub(crate) fn encode_inode_attr(w: &mut BinWriter, attr: &InodeAttr) -> Result<(), WireError> {
    w.put_u64(attr.inode);
    w.put_u64(attr.parent);
    w.put_u8(attr.kind as u8);
    w.put_u32(attr.mode);
    w.put_u32(attr.uid);
    w.put_u32(attr.gid);
    w.put_u64(attr.size);
    w.put_u64(attr.mtime_unix_ms);
    w.put_u64(attr.atime_unix_ms);
    w.put_u32(attr.nlink);
    if let Some(target) = attr.checked_target()? {
        w.buf.extend_from_slice(target);
    }
    Ok(())
}

pub(crate) fn decode_inode_attr(r: &mut BinReader<'_>) -> Result<InodeAttr, WireError> {
    let mut attr = InodeAttr {
        symlink_target: None,
        inode: r.get_u64()?,
        parent: r.get_u64()?,
        kind: FileKind::from_u8(r.get_u8()?)?,
        mode: r.get_u32()?,
        uid: r.get_u32()?,
        gid: r.get_u32()?,
        size: r.get_u64()?,
        mtime_unix_ms: r.get_u64()?,
        atime_unix_ms: r.get_u64()?,
        nlink: r.get_u32()?,
    };
    if attr.kind == FileKind::Symlink {
        if !(1..=4095).contains(&attr.size) {
            return Err(WireError::InvalidField("invalid symlink size"));
        }
        let target = r.take(attr.size as usize)?;
        if !valid_symlink_target(target) {
            return Err(WireError::InvalidField("invalid symlink target"));
        }
        attr.symlink_target = Some(target.to_vec());
    }
    Ok(attr)
}

pub(crate) fn encode_byte_range_lock(w: &mut BinWriter, lock: &ByteRangeLock) {
    w.put_u64(lock.owner);
    w.put_u8(lock.kind as u8);
    w.put_u64(lock.start);
    w.put_u64(lock.len);
}

pub(crate) fn decode_byte_range_lock(r: &mut BinReader<'_>) -> Result<ByteRangeLock, WireError> {
    Ok(ByteRangeLock {
        owner: r.get_u64()?,
        kind: LockKind::from_u8(r.get_u8()?)?,
        start: r.get_u64()?,
        len: r.get_u64()?,
    })
}

/// Per-volume UID/GID ownership mapping policy (`V6`).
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

pub(crate) fn encode_ownership_map(w: &mut BinWriter, map: &OwnershipMap) {
    match *map {
        OwnershipMap::Passthrough => w.put_u8(0),
        OwnershipMap::Offset {
            uid_offset,
            gid_offset,
        } => {
            w.put_u8(1);
            w.put_u32(uid_offset);
            w.put_u32(gid_offset);
        }
        OwnershipMap::Squash { uid, gid } => {
            w.put_u8(2);
            w.put_u32(uid);
            w.put_u32(gid);
        }
    }
}

pub(crate) fn decode_ownership_map(r: &mut BinReader<'_>) -> Result<OwnershipMap, WireError> {
    match r.get_u8()? {
        0 => Ok(OwnershipMap::Passthrough),
        1 => Ok(OwnershipMap::Offset {
            uid_offset: r.get_u32()?,
            gid_offset: r.get_u32()?,
        }),
        2 => Ok(OwnershipMap::Squash {
            uid: r.get_u32()?,
            gid: r.get_u32()?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "ownership_map",
            value: u64::from(v),
        }),
    }
}

/// Encoded wire length of one [`ExtentDelta`] carrying [`ExtentBacking::Blob`]:
/// `file_offset (8) + len (8) + backing_tag (1) + blob_id (BlobId::WIRE_LEN) + offset (4) + len (4)`.
pub(crate) const BLOB_EXTENT_DELTA_WIRE_LEN: usize = 8 + 8 + 1 + BlobId::WIRE_LEN + 4 + 4;

/// Fixed frame header bytes for a [`VolumeRequest::PublishDirBatch`] request frame.
const DIR_BATCH_FRAME_HEADER_LEN: usize = VolumeFrameHeader::WIRE_LEN + 8 + 8 + 2 + 8 + 8 + 4;

/// Exact encoded frame length (including [`VolumeFrameHeader`]) of a [`VolumeMessage::Request`]
/// carrying [`VolumeRequest::Publish`] with `delta_count` [`ExtentBacking::Blob`] deltas and an
/// optional `expected_base_versions` list of length `expected_versions_count`.
pub(crate) fn publish_request_frame_len(
    delta_count: usize,
    expected_versions_count: Option<usize>,
) -> usize {
    // VolumeFrameHeader (20) + session_id (8) + seq (8) + tag (2)
    // + inode (8) + lease_epoch (8) + deltas_len (4) + mtime_unix_ms (8) + expected_opt_tag (1).
    const FIXED: usize = VolumeFrameHeader::WIRE_LEN + 8 + 8 + 2 + 8 + 8 + 4 + 8 + 1;
    let deltas_bytes = delta_count.saturating_mul(BLOB_EXTENT_DELTA_WIRE_LEN);
    let versions_bytes = match expected_versions_count {
        None => 0,
        Some(n) => 4usize.saturating_add(n.saturating_mul(16)),
    };
    FIXED
        .saturating_add(deltas_bytes)
        .saturating_add(versions_bytes)
}

/// Maximum number of [`ExtentBacking::Blob`] [`ExtentDelta`] entries that fit inside a
/// single-op [`VolumeRequest::PublishDirBatch`] carrying [`DirBatchOp::CreateFile`] with
/// filename `name` under `frame_limit`.
///
/// Returns `Err(WireError::FrameTooLarge { .. })` when even zero extents exceed `frame_limit`.
pub(crate) fn create_file_extent_capacity(
    name: &str,
    frame_limit: usize,
) -> Result<usize, WireError> {
    if name.len() > MAX_WIRE_STRING_LEN {
        return Err(WireError::InvalidField("string exceeds wire max length"));
    }
    // op_tag (1) + parent (8) + inode (8) + name_len (4) + name.len()
    // + mode (4) + uid (4) + gid (4) + extents_len (4) + size (8) + mtime_unix_ms (8).
    const CREATE_FILE_FIXED: usize = 1 + 8 + 8 + 4 + 4 + 4 + 4 + 4 + 8 + 8;
    let base_frame_len = DIR_BATCH_FRAME_HEADER_LEN
        .saturating_add(CREATE_FILE_FIXED)
        .saturating_add(name.len());
    if base_frame_len > frame_limit {
        return Err(WireError::FrameTooLarge {
            len: base_frame_len.try_into().unwrap_or(u32::MAX),
            max: frame_limit.try_into().unwrap_or(u32::MAX),
        });
    }
    Ok(((frame_limit - base_frame_len) / BLOB_EXTENT_DELTA_WIRE_LEN).min(MAX_WIRE_VEC_LEN))
}

/// Account for the transport's complete-frame limit, including RVVM's
/// header, session and sequence, request tag, directory, epoch and operation count.
pub(crate) fn dir_batch_prefix(ops: &[DirBatchOp], frame_limit: usize) -> Result<usize, WireError> {
    let mut w = BinWriter::new();
    for (index, op) in ops.iter().enumerate() {
        encode_dir_batch_op(&mut w, op)?;
        let frame_len = DIR_BATCH_FRAME_HEADER_LEN + w.buf.len();
        if frame_len > frame_limit {
            if index == 0 {
                return Err(WireError::FrameTooLarge {
                    len: frame_len.try_into().unwrap_or(u32::MAX),
                    max: frame_limit.try_into().unwrap_or(u32::MAX),
                });
            }
            return Ok(index);
        }
    }
    Ok(ops.len())
}

pub(crate) fn encode_dir_batch_op(w: &mut BinWriter, op: &DirBatchOp) -> Result<(), WireError> {
    match op {
        DirBatchOp::CreateFile {
            parent,
            inode,
            name,
            mode,
            uid,
            gid,
            extents,
            size,
            mtime_unix_ms,
        } => {
            w.put_u8(1);
            w.put_u64(*parent);
            w.put_u64(*inode);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_len(extents.len())?;
            for d in extents {
                encode_extent_delta(w, d)?;
            }
            w.put_u64(*size);
            w.put_u64(*mtime_unix_ms);
        }
        DirBatchOp::Mkdir {
            parent,
            inode,
            name,
            mode,
            uid,
            gid,
            mtime_unix_ms,
        } => {
            w.put_u8(2);
            w.put_u64(*parent);
            w.put_u64(*inode);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_u64(*mtime_unix_ms);
        }
        DirBatchOp::Symlink {
            parent,
            inode,
            name,
            target,
            mode,
            uid,
            gid,
            mtime_unix_ms,
        } => {
            w.put_u8(5);
            w.put_u64(*parent);
            w.put_u64(*inode);
            w.put_str(name)?;
            w.put_len(target.len())?;
            w.buf.extend_from_slice(target);
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_u64(*mtime_unix_ms);
        }
        DirBatchOp::Unlink {
            parent,
            name,
            is_dir,
        } => {
            w.put_u8(3);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_bool(*is_dir);
        }
        DirBatchOp::Setattr {
            inode,
            mode,
            uid,
            gid,
            mtime_unix_ms,
        } => {
            w.put_u8(4);
            w.put_u64(*inode);
            w.put_opt_u32(*mode);
            w.put_opt_u32(*uid);
            w.put_opt_u32(*gid);
            w.put_opt_u64(*mtime_unix_ms);
        }
    }
    Ok(())
}

pub(crate) fn decode_dir_batch_op(r: &mut BinReader<'_>) -> Result<DirBatchOp, WireError> {
    match r.get_u8()? {
        1 => {
            let parent = r.get_u64()?;
            let inode = r.get_u64()?;
            let name = r.get_string()?;
            let mode = r.get_u32()?;
            let uid = r.get_u32()?;
            let gid = r.get_u32()?;
            let n_ext = r.get_len(17)?;
            let mut extents = Vec::with_capacity(n_ext);
            for _ in 0..n_ext {
                extents.push(decode_extent_delta(r)?);
            }
            let size = r.get_u64()?;
            let mtime_unix_ms = r.get_u64()?;
            Ok(DirBatchOp::CreateFile {
                parent,
                inode,
                name,
                mode,
                uid,
                gid,
                extents,
                size,
                mtime_unix_ms,
            })
        }
        2 => Ok(DirBatchOp::Mkdir {
            parent: r.get_u64()?,
            inode: r.get_u64()?,
            name: r.get_string()?,
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
            mtime_unix_ms: r.get_u64()?,
        }),
        5 => Ok(DirBatchOp::Symlink {
            parent: r.get_u64()?,
            inode: r.get_u64()?,
            name: r.get_string()?,
            target: {
                let len = r.get_len(1)?;
                let target = r.take(len)?;
                if !valid_symlink_target(target) {
                    return Err(WireError::InvalidField("invalid symlink target"));
                }
                target.to_vec()
            },
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
            mtime_unix_ms: r.get_u64()?,
        }),
        3 => Ok(DirBatchOp::Unlink {
            parent: r.get_u64()?,
            name: r.get_string()?,
            is_dir: r.get_bool()?,
        }),
        4 => Ok(DirBatchOp::Setattr {
            inode: r.get_u64()?,
            mode: r.get_opt_u32()?,
            uid: r.get_opt_u32()?,
            gid: r.get_opt_u32()?,
            mtime_unix_ms: r.get_opt_u64()?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "dir_batch_op",
            value: u64::from(v),
        }),
    }
}

fn encode_recall_notice(w: &mut BinWriter, notice: &RecallNotice) {
    match *notice {
        RecallNotice::FileRecall {
            volume_id,
            inode,
            epoch,
            reason,
        } => {
            w.put_u8(1);
            w.put_u64(volume_id);
            w.put_u64(inode);
            w.put_u64(epoch);
            w.put_u8(reason as u8);
        }
        RecallNotice::DirRecall {
            volume_id,
            dir_inode,
            epoch,
            reason,
        } => {
            w.put_u8(2);
            w.put_u64(volume_id);
            w.put_u64(dir_inode);
            w.put_u64(epoch);
            w.put_u8(reason as u8);
        }
    }
}

fn decode_recall_notice(r: &mut BinReader<'_>) -> Result<RecallNotice, WireError> {
    match r.get_u8()? {
        1 => Ok(RecallNotice::FileRecall {
            volume_id: r.get_u64()?,
            inode: r.get_u64()?,
            epoch: r.get_u64()?,
            reason: RecallReason::from_u8(r.get_u8()?)?,
        }),
        2 => Ok(RecallNotice::DirRecall {
            volume_id: r.get_u64()?,
            dir_inode: r.get_u64()?,
            epoch: r.get_u64()?,
            reason: RecallReason::from_u8(r.get_u8()?)?,
        }),
        v => Err(WireError::InvalidDiscriminant {
            field: "recall_notice",
            value: u64::from(v),
        }),
    }
}

fn encode_request_envelope(
    w: &mut BinWriter,
    env: &VolumeRequestEnvelope,
) -> Result<(), WireError> {
    w.put_u64(env.session_id);
    w.put_u64(env.seq);
    encode_request(w, &env.request)
}

fn decode_request_envelope(r: &mut BinReader<'_>) -> Result<VolumeRequestEnvelope, WireError> {
    Ok(VolumeRequestEnvelope {
        session_id: r.get_u64()?,
        seq: r.get_u64()?,
        request: decode_request(r)?,
    })
}

fn encode_request(w: &mut BinWriter, req: &VolumeRequest) -> Result<(), WireError> {
    match req {
        VolumeRequest::OpenSession {
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            client_instance,
            held_leases,
        } => {
            w.put_u16(3);
            w.put_u64(*volume_id);
            w.put_u64(*tenant_id);
            w.put_job_id(*job_id);
            w.put_u64(placement_epoch.0);
            w.put_u64(*client_instance);
            w.put_len(held_leases.len())?;
            for l in held_leases {
                encode_held_lease(w, l);
            }
        }
        VolumeRequest::Lookup { parent, name } => {
            w.put_u16(4);
            w.put_u64(*parent);
            w.put_str(name)?;
        }
        VolumeRequest::Readdir { dir } => {
            w.put_u16(5);
            w.put_u64(*dir);
        }
        VolumeRequest::Getattr { inode } => {
            w.put_u16(6);
            w.put_u64(*inode);
        }
        VolumeRequest::Setattr {
            inode,
            mode,
            uid,
            gid,
            size,
            mtime_unix_ms,
            atime_unix_ms,
        } => {
            w.put_u16(7);
            w.put_u64(*inode);
            w.put_opt_u32(*mode);
            w.put_opt_u32(*uid);
            w.put_opt_u32(*gid);
            w.put_opt_u64(*size);
            w.put_opt_u64(*mtime_unix_ms);
            w.put_opt_u64(*atime_unix_ms);
        }
        VolumeRequest::Create {
            parent,
            name,
            mode,
            uid,
            gid,
            exclusive,
        } => {
            w.put_u16(8);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
            w.put_bool(*exclusive);
        }
        VolumeRequest::Mkdir {
            parent,
            name,
            mode,
            uid,
            gid,
        } => {
            w.put_u16(9);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
        }
        VolumeRequest::Symlink {
            parent,
            name,
            target,
            mode,
            uid,
            gid,
        } => {
            w.put_u16(31);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_len(target.len())?;
            w.buf.extend_from_slice(target);
            w.put_u32(*mode);
            w.put_u32(*uid);
            w.put_u32(*gid);
        }
        VolumeRequest::Unlink {
            parent,
            name,
            is_dir,
        } => {
            w.put_u16(10);
            w.put_u64(*parent);
            w.put_str(name)?;
            w.put_bool(*is_dir);
        }
        VolumeRequest::Rename {
            old_parent,
            old_name,
            new_parent,
            new_name,
        } => {
            w.put_u16(11);
            w.put_u64(*old_parent);
            w.put_str(old_name)?;
            w.put_u64(*new_parent);
            w.put_str(new_name)?;
        }
        VolumeRequest::Truncate {
            inode,
            new_size,
            lease_epoch,
            mtime_unix_ms,
        } => {
            w.put_u16(12);
            w.put_u64(*inode);
            w.put_u64(*new_size);
            w.put_opt_u64(*lease_epoch);
            w.put_u64(*mtime_unix_ms);
        }
        VolumeRequest::AcquireLease { inode, mode } => {
            w.put_u16(13);
            w.put_u64(*inode);
            w.put_u8(*mode as u8);
        }
        VolumeRequest::ReleaseLease { inode, epoch } => {
            w.put_u16(14);
            w.put_u64(*inode);
            w.put_u64(*epoch);
        }
        VolumeRequest::Publish {
            inode,
            lease_epoch,
            deltas,
            mtime_unix_ms,
            expected_base_versions,
        } => {
            w.put_u16(15);
            w.put_u64(*inode);
            w.put_u64(*lease_epoch);
            w.put_len(deltas.len())?;
            for d in deltas {
                encode_extent_delta(w, d)?;
            }
            w.put_u64(*mtime_unix_ms);
            match expected_base_versions {
                None => w.put_u8(0),
                Some(pairs) => {
                    w.put_u8(1);
                    w.put_u64_pairs(pairs)?;
                }
            }
        }
        VolumeRequest::Lock {
            inode,
            owner,
            kind,
            start,
            len,
        } => {
            w.put_u16(16);
            w.put_u64(*inode);
            w.put_u64(*owner);
            w.put_u8(*kind as u8);
            w.put_u64(*start);
            w.put_u64(*len);
        }
        VolumeRequest::HandoverLocks {
            inode,
            lease_epoch,
            locks,
        } => {
            w.put_u16(17);
            w.put_u64(*inode);
            w.put_u64(*lease_epoch);
            w.put_len(locks.len())?;
            for l in locks {
                encode_byte_range_lock(w, l);
            }
        }
        VolumeRequest::AcquireDirLease {
            dir_inode,
            reserved_ino_count,
        } => {
            w.put_u16(18);
            w.put_u64(*dir_inode);
            w.put_u32(*reserved_ino_count);
        }
        VolumeRequest::ReleaseDirLease { dir_inode, epoch } => {
            w.put_u16(19);
            w.put_u64(*dir_inode);
            w.put_u64(*epoch);
        }
        VolumeRequest::PublishDirBatch {
            dir_inode,
            epoch,
            ops,
        } => {
            w.put_u16(20);
            w.put_u64(*dir_inode);
            w.put_u64(*epoch);
            w.put_len(ops.len())?;
            for op in ops {
                encode_dir_batch_op(w, op)?;
            }
        }
        VolumeRequest::ReportRecallProgress {
            inode,
            epoch,
            bytes_remaining,
        } => {
            w.put_u16(21);
            w.put_u64(*inode);
            w.put_u64(*epoch);
            w.put_u64(*bytes_remaining);
        }
        VolumeRequest::AnnouncePause {
            job_id,
            until_unix_ms,
        } => {
            w.put_u16(22);
            w.put_job_id(*job_id);
            w.put_u64(*until_unix_ms);
        }
        VolumeRequest::PollRecalls { volume_id, job_id } => {
            w.put_u16(28);
            w.put_u64(*volume_id);
            w.put_job_id(*job_id);
        }
        VolumeRequest::CheckWritableSharedMmap { inode } => {
            w.put_u16(29);
            w.put_u64(*inode);
        }
        VolumeRequest::GetExtents {
            inode,
            after_offset,
            max_bytes,
        } => {
            w.put_u16(32);
            w.put_u64(*inode);
            w.put_opt_u64(*after_offset);
            w.put_u32(*max_bytes);
        }
    }
    Ok(())
}

fn decode_request(r: &mut BinReader<'_>) -> Result<VolumeRequest, WireError> {
    match r.get_u16()? {
        3 => {
            let volume_id = r.get_u64()?;
            let tenant_id = r.get_u64()?;
            let job_id = r.get_job_id()?;
            let placement_epoch = PlacementEpoch(r.get_u64()?);
            let client_instance = r.get_u64()?;
            let n = r.get_len(17)?;
            let mut held_leases = Vec::with_capacity(n);
            for _ in 0..n {
                held_leases.push(decode_held_lease(r)?);
            }
            Ok(VolumeRequest::OpenSession {
                volume_id,
                tenant_id,
                job_id,
                placement_epoch,
                client_instance,
                held_leases,
            })
        }
        4 => Ok(VolumeRequest::Lookup {
            parent: r.get_u64()?,
            name: r.get_string()?,
        }),
        5 => Ok(VolumeRequest::Readdir { dir: r.get_u64()? }),
        6 => Ok(VolumeRequest::Getattr {
            inode: r.get_u64()?,
        }),
        7 => Ok(VolumeRequest::Setattr {
            inode: r.get_u64()?,
            mode: r.get_opt_u32()?,
            uid: r.get_opt_u32()?,
            gid: r.get_opt_u32()?,
            size: r.get_opt_u64()?,
            mtime_unix_ms: r.get_opt_u64()?,
            atime_unix_ms: r.get_opt_u64()?,
        }),
        8 => Ok(VolumeRequest::Create {
            parent: r.get_u64()?,
            name: r.get_string()?,
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
            exclusive: r.get_bool()?,
        }),
        9 => Ok(VolumeRequest::Mkdir {
            parent: r.get_u64()?,
            name: r.get_string()?,
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
        }),
        31 => Ok(VolumeRequest::Symlink {
            parent: r.get_u64()?,
            name: r.get_string()?,
            target: {
                let len = r.get_len(1)?;
                r.take(len)?.to_vec()
            },
            mode: r.get_u32()?,
            uid: r.get_u32()?,
            gid: r.get_u32()?,
        }),
        10 => Ok(VolumeRequest::Unlink {
            parent: r.get_u64()?,
            name: r.get_string()?,
            is_dir: r.get_bool()?,
        }),
        11 => Ok(VolumeRequest::Rename {
            old_parent: r.get_u64()?,
            old_name: r.get_string()?,
            new_parent: r.get_u64()?,
            new_name: r.get_string()?,
        }),
        12 => Ok(VolumeRequest::Truncate {
            inode: r.get_u64()?,
            new_size: r.get_u64()?,
            lease_epoch: r.get_opt_u64()?,
            mtime_unix_ms: r.get_u64()?,
        }),
        13 => Ok(VolumeRequest::AcquireLease {
            inode: r.get_u64()?,
            mode: LeaseMode::from_u8(r.get_u8()?)?,
        }),
        14 => Ok(VolumeRequest::ReleaseLease {
            inode: r.get_u64()?,
            epoch: r.get_u64()?,
        }),
        15 => {
            let inode = r.get_u64()?;
            let lease_epoch = r.get_u64()?;
            let n = r.get_len(17)?;
            let mut deltas = Vec::with_capacity(n);
            for _ in 0..n {
                deltas.push(decode_extent_delta(r)?);
            }
            let mtime_unix_ms = r.get_u64()?;
            let expected_base_versions = match r.get_u8()? {
                0 => None,
                1 => Some(r.get_u64_pairs()?),
                other => {
                    return Err(WireError::InvalidDiscriminant {
                        field: "expected_base_versions",
                        value: u64::from(other),
                    });
                }
            };
            Ok(VolumeRequest::Publish {
                inode,
                lease_epoch,
                deltas,
                mtime_unix_ms,
                expected_base_versions,
            })
        }
        16 => Ok(VolumeRequest::Lock {
            inode: r.get_u64()?,
            owner: r.get_u64()?,
            kind: LockKind::from_u8(r.get_u8()?)?,
            start: r.get_u64()?,
            len: r.get_u64()?,
        }),
        17 => {
            let inode = r.get_u64()?;
            let lease_epoch = r.get_u64()?;
            let n = r.get_len(25)?;
            let mut locks = Vec::with_capacity(n);
            for _ in 0..n {
                locks.push(decode_byte_range_lock(r)?);
            }
            Ok(VolumeRequest::HandoverLocks {
                inode,
                lease_epoch,
                locks,
            })
        }
        18 => Ok(VolumeRequest::AcquireDirLease {
            dir_inode: r.get_u64()?,
            reserved_ino_count: r.get_u32()?,
        }),
        19 => Ok(VolumeRequest::ReleaseDirLease {
            dir_inode: r.get_u64()?,
            epoch: r.get_u64()?,
        }),
        20 => {
            let dir_inode = r.get_u64()?;
            let epoch = r.get_u64()?;
            let n = r.get_len(9)?;
            let mut ops = Vec::with_capacity(n);
            for _ in 0..n {
                ops.push(decode_dir_batch_op(r)?);
            }
            Ok(VolumeRequest::PublishDirBatch {
                dir_inode,
                epoch,
                ops,
            })
        }
        21 => Ok(VolumeRequest::ReportRecallProgress {
            inode: r.get_u64()?,
            epoch: r.get_u64()?,
            bytes_remaining: r.get_u64()?,
        }),
        22 => Ok(VolumeRequest::AnnouncePause {
            job_id: r.get_job_id()?,
            until_unix_ms: r.get_u64()?,
        }),
        28 => Ok(VolumeRequest::PollRecalls {
            volume_id: r.get_u64()?,
            job_id: r.get_job_id()?,
        }),
        29 => Ok(VolumeRequest::CheckWritableSharedMmap {
            inode: r.get_u64()?,
        }),
        32 => Ok(VolumeRequest::GetExtents {
            inode: r.get_u64()?,
            after_offset: r.get_opt_u64()?,
            max_bytes: r.get_u32()?,
        }),
        other => Err(WireError::InvalidDiscriminant {
            field: "volume_request",
            value: u64::from(other),
        }),
    }
}

fn encode_response(w: &mut BinWriter, resp: &VolumeResponse) -> Result<(), WireError> {
    match resp {
        VolumeResponse::Unit => w.put_u16(1),
        VolumeResponse::SessionOpened {
            session_id,
            leader_term,
            revoked_leases,
        } => {
            w.put_u16(4);
            w.put_u64(*session_id);
            w.put_u64(leader_term.0);
            w.put_len(revoked_leases.len())?;
            for l in revoked_leases {
                encode_held_lease(w, l);
            }
        }
        VolumeResponse::Attr { attr } => {
            w.put_u16(5);
            encode_inode_attr(w, attr)?;
        }
        VolumeResponse::Getattr {
            attr,
            extents,
            has_more_extents,
        } => {
            w.put_u16(6);
            encode_inode_attr(w, attr)?;
            w.put_len(extents.len())?;
            for e in extents {
                encode_extent(w, e)?;
            }
            w.put_bool(*has_more_extents);
        }
        VolumeResponse::Readdir { entries } => {
            w.put_u16(7);
            w.put_len(entries.len())?;
            for e in entries {
                w.put_str(&e.name)?;
                w.put_u64(e.inode);
                w.put_u8(e.kind as u8);
            }
        }
        VolumeResponse::LeaseGranted {
            epoch,
            size,
            extents,
            has_more_extents,
        } => {
            w.put_u16(8);
            w.put_u64(*epoch);
            w.put_u64(*size);
            w.put_len(extents.len())?;
            for e in extents {
                encode_extent(w, e)?;
            }
            w.put_bool(*has_more_extents);
        }
        VolumeResponse::LeasePendingRecall { holder_job_id } => {
            w.put_u16(9);
            w.put_job_id(*holder_job_id);
        }
        VolumeResponse::Publish {
            new_size,
            committed_versions,
        } => {
            w.put_u16(10);
            w.put_u64(*new_size);
            w.put_u64_pairs(committed_versions)?;
        }
        VolumeResponse::Lock {
            result,
            revalidated_size,
            extent_versions,
            extent_versions_truncated,
        } => {
            w.put_u16(11);
            w.put_u8(*result as u8);
            w.put_u64(*revalidated_size);
            w.put_u64_pairs(extent_versions)?;
            w.put_bool(*extent_versions_truncated);
        }
        VolumeResponse::DirLeaseGranted {
            epoch,
            ino_start,
            ino_count,
            ownership,
        } => {
            w.put_u16(12);
            w.put_u64(*epoch);
            w.put_u64(*ino_start);
            w.put_u32(*ino_count);
            encode_ownership_map(w, ownership);
        }
        VolumeResponse::DirLeasePendingRecall { holder_job_id } => {
            w.put_u16(13);
            w.put_job_id(*holder_job_id);
        }
        VolumeResponse::PublishDirBatch { applied } => {
            w.put_u16(14);
            w.put_u32(*applied);
        }
        VolumeResponse::Recalls { notices } => {
            w.put_u16(20);
            w.put_len(notices.len())?;
            for n in notices {
                encode_recall_notice(w, n);
            }
        }
        VolumeResponse::WritableSharedMmapAllowed {
            allowed,
            holder_epoch,
        } => {
            w.put_u16(21);
            w.put_bool(*allowed);
            w.put_opt_u64(*holder_epoch);
        }
        VolumeResponse::Unlinked { deleted_inode } => {
            w.put_u16(23);
            w.put_u64(*deleted_inode);
        }
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            w.put_u16(24);
            encode_inode_attr(w, attr)?;
            w.put_opt_u64(*replaced_inode);
        }
        VolumeResponse::Extents {
            size,
            extents,
            has_more,
        } => {
            w.put_u16(25);
            w.put_u64(*size);
            w.put_len(extents.len())?;
            for e in extents {
                encode_extent(w, e)?;
            }
            w.put_bool(*has_more);
        }
    }
    Ok(())
}

fn decode_response(r: &mut BinReader<'_>) -> Result<VolumeResponse, WireError> {
    match r.get_u16()? {
        1 => Ok(VolumeResponse::Unit),
        4 => {
            let session_id = r.get_u64()?;
            let leader_term = LeaderTerm(r.get_u64()?);
            let n = r.get_len(17)?;
            let mut revoked_leases = Vec::with_capacity(n);
            for _ in 0..n {
                revoked_leases.push(decode_held_lease(r)?);
            }
            Ok(VolumeResponse::SessionOpened {
                session_id,
                leader_term,
                revoked_leases,
            })
        }
        5 => Ok(VolumeResponse::Attr {
            attr: decode_inode_attr(r)?,
        }),
        6 => {
            let attr = decode_inode_attr(r)?;
            let n = r.get_len(25)?;
            let mut extents = Vec::with_capacity(n);
            for _ in 0..n {
                extents.push(decode_extent(r)?);
            }
            let has_more_extents = r.get_bool()?;
            Ok(VolumeResponse::Getattr {
                attr,
                extents,
                has_more_extents,
            })
        }
        7 => {
            let n = r.get_len(13)?;
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                let name = r.get_string()?;
                let inode = r.get_u64()?;
                let kind = FileKind::from_u8(r.get_u8()?)?;
                entries.push(DirEntry { name, inode, kind });
            }
            Ok(VolumeResponse::Readdir { entries })
        }
        8 => {
            let epoch = r.get_u64()?;
            let size = r.get_u64()?;
            let n = r.get_len(25)?;
            let mut extents = Vec::with_capacity(n);
            for _ in 0..n {
                extents.push(decode_extent(r)?);
            }
            let has_more_extents = r.get_bool()?;
            Ok(VolumeResponse::LeaseGranted {
                epoch,
                size,
                extents,
                has_more_extents,
            })
        }
        9 => Ok(VolumeResponse::LeasePendingRecall {
            holder_job_id: r.get_job_id()?,
        }),
        10 => Ok(VolumeResponse::Publish {
            new_size: r.get_u64()?,
            committed_versions: r.get_u64_pairs()?,
        }),
        11 => Ok(VolumeResponse::Lock {
            result: LockResult::from_u8(r.get_u8()?)?,
            revalidated_size: r.get_u64()?,
            extent_versions: r.get_u64_pairs()?,
            extent_versions_truncated: r.get_bool()?,
        }),
        12 => Ok(VolumeResponse::DirLeaseGranted {
            epoch: r.get_u64()?,
            ino_start: r.get_u64()?,
            ino_count: r.get_u32()?,
            ownership: decode_ownership_map(r)?,
        }),
        13 => Ok(VolumeResponse::DirLeasePendingRecall {
            holder_job_id: r.get_job_id()?,
        }),
        14 => Ok(VolumeResponse::PublishDirBatch {
            applied: r.get_u32()?,
        }),
        20 => {
            let n = r.get_len(26)?;
            let mut notices = Vec::with_capacity(n);
            for _ in 0..n {
                notices.push(decode_recall_notice(r)?);
            }
            Ok(VolumeResponse::Recalls { notices })
        }
        21 => Ok(VolumeResponse::WritableSharedMmapAllowed {
            allowed: r.get_bool()?,
            holder_epoch: r.get_opt_u64()?,
        }),
        23 => Ok(VolumeResponse::Unlinked {
            deleted_inode: r.get_u64()?,
        }),
        24 => Ok(VolumeResponse::Renamed {
            attr: decode_inode_attr(r)?,
            replaced_inode: r.get_opt_u64()?,
        }),
        25 => {
            let size = r.get_u64()?;
            let n = r.get_len(25)?;
            let mut extents = Vec::with_capacity(n);
            for _ in 0..n {
                extents.push(decode_extent(r)?);
            }
            let has_more = r.get_bool()?;
            Ok(VolumeResponse::Extents {
                size,
                extents,
                has_more,
            })
        }
        other => Err(WireError::InvalidDiscriminant {
            field: "volume_response",
            value: u64::from(other),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_protocol::{BlobClass, BlobTag, HashAlgorithm};

    fn sample_blob_delta(index: usize) -> ExtentDelta {
        ExtentDelta {
            file_offset: (index as u64) * EXTENT_ALIGN,
            len: EXTENT_ALIGN,
            backing: ExtentBacking::Blob(BlobSlice {
                blob_id: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
                    [0xAB; 32],
                ),
                offset: (index as u32) * (EXTENT_ALIGN as u32),
                len: EXTENT_ALIGN as u32,
            }),
        }
    }

    #[test]
    fn publish_request_frame_len_matches_encoded_frame_exact() {
        let cases = [
            (0usize, None),
            (1, None),
            (17, None),
            (0, Some(0)),
            (1, Some(1)),
            (5, Some(12)),
            (256, Some(512)),
        ];
        for (delta_count, expected_versions_count) in cases {
            let deltas: Vec<ExtentDelta> = (0..delta_count).map(sample_blob_delta).collect();
            let expected_base_versions = expected_versions_count.map(|n| {
                (0..n)
                    .map(|i| ((i as u64) * EXTENT_ALIGN, i as u64))
                    .collect::<Vec<_>>()
            });
            let encoded = VolumeMessage::Request(VolumeRequestEnvelope {
                session_id: 42,
                seq: 7,
                request: VolumeRequest::Publish {
                    inode: 99,
                    lease_epoch: 3,
                    deltas,
                    mtime_unix_ms: 1_700_000_000_000,
                    expected_base_versions,
                },
            })
            .encode_frame(11)
            .expect("encode Publish frame");
            assert_eq!(
                publish_request_frame_len(delta_count, expected_versions_count),
                encoded.len(),
                "mismatch for delta_count={delta_count}, expected_versions_count={expected_versions_count:?}"
            );
        }
    }

    #[test]
    fn create_file_extent_capacity_matches_encoded_frame_and_dir_batch_prefix() {
        for (name, frame_limit) in [
            ("large", 120 * 1024),
            ("a-longer-file-name.dat", 120 * 1024),
            ("x", 256),
            (
                "exact-zero",
                DIR_BATCH_FRAME_HEADER_LEN + 53 + "exact-zero".len(),
            ),
        ] {
            let cap = create_file_extent_capacity(name, frame_limit)
                .expect("frame_limit must fit at least 0 extents");

            let make_op = |n: usize| DirBatchOp::CreateFile {
                parent: ROOT_INODE,
                inode: 100,
                name: name.to_string(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                extents: (0..n).map(sample_blob_delta).collect(),
                size: (n as u64) * EXTENT_ALIGN,
                mtime_unix_ms: 1_700_000_000_000,
            };

            let op_at_cap = make_op(cap);
            let encoded_at_cap = VolumeMessage::Request(VolumeRequestEnvelope {
                session_id: 1,
                seq: 2,
                request: VolumeRequest::PublishDirBatch {
                    dir_inode: ROOT_INODE,
                    epoch: 3,
                    ops: vec![op_at_cap.clone()],
                },
            })
            .encode_frame(1)
            .expect("encode CreateFile at capacity");
            assert!(
                encoded_at_cap.len() <= frame_limit,
                "at-cap frame {} exceeded limit {frame_limit}",
                encoded_at_cap.len()
            );
            assert!(
                frame_limit - encoded_at_cap.len() < BLOB_EXTENT_DELTA_WIRE_LEN,
                "at-cap frame left room for another extent: {} vs {frame_limit}",
                encoded_at_cap.len()
            );
            assert_eq!(dir_batch_prefix(&[op_at_cap], frame_limit).unwrap(), 1);

            let op_over_cap = make_op(cap + 1);
            let encoded_over_cap = VolumeMessage::Request(VolumeRequestEnvelope {
                session_id: 1,
                seq: 2,
                request: VolumeRequest::PublishDirBatch {
                    dir_inode: ROOT_INODE,
                    epoch: 3,
                    ops: vec![op_over_cap.clone()],
                },
            })
            .encode_frame(1)
            .expect("encode CreateFile over capacity");
            assert!(
                encoded_over_cap.len() > frame_limit,
                "over-cap frame {} must exceed limit {frame_limit}",
                encoded_over_cap.len()
            );
            assert!(matches!(
                dir_batch_prefix(&[op_over_cap], frame_limit),
                Err(WireError::FrameTooLarge { .. })
            ));
        }

        // One byte smaller than the zero-extent CreateFile frame must fail with FrameTooLarge.
        let name = "too-small";
        let min_frame = DIR_BATCH_FRAME_HEADER_LEN + 53 + name.len();
        assert_eq!(create_file_extent_capacity(name, min_frame).unwrap(), 0);
        assert!(matches!(
            create_file_extent_capacity(name, min_frame - 1),
            Err(WireError::FrameTooLarge { .. })
        ));
    }
}
