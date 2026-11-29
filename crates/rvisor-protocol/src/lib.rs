#![forbid(unsafe_code)]

//! Fixed-layout, versioned wire types and log records shared across rvisor tiers.
//!
//! Every hot-path record uses an explicit little-endian fixed-size binary layout
//! with zero implicit padding and a schema version field. Every wire protocol
//! negotiates a version and supports versions `N` and `N - 1` as the protocol
//! evolves.

pub mod ids;
pub mod records;
pub mod warden;
pub mod worker;

pub use ids::{
    Attempt, BlobClass, BlobId, BlobTag, Digest, HashAlgorithm, JobId, LeaderTerm, LeaseTerm,
    PlacementEpoch, PolicyId, RequestId, ShapeClassId, ShardId, TenantId, WorkerId,
};
pub use records::{
    AffinityHint, CreateFlags, CreateMode, ExitReason, ExitRecord, JobCreateRequest, JobKind,
    JobRuntime, JobTier, PlacementKind, PlacementRecord, PreemptionOutcome,
};
pub use warden::{WardenControlMessage, WardenStartColdBoot, WardenStatus, WardenTerminate};
pub use worker::{
    AdmitDecision, CancelRequest, CancelResponse, CancelStatus, DrainRequest, DrainResponse,
    ExitReport, FrameHeader, HostArch, HostProbe, JobLimits, JoinRequest, JoinResponse,
    LeaseRenewRequest, LeaseRenewResponse, ReadyOutcome, RefusalReason, ShardWatermark,
    SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotResponse, SnapshotStatus,
    SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnMode, SpawnReadyEvent, SpawnSource,
    TelemetryBatch, TerminateRequest, TerminateResponse, TerminateStatus, WorkerMessage,
};
pub use worker::{GpuClass, GpuSlotClass, MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES};

/// Current wire protocol version.
///
/// Version 2 adds M5 control-plane messages (`TelemetryBatch`, `LeaseRenew*`,
/// `Snapshot*`, and `WardenControlMessage::RenewLease*`) while keeping all v1
/// frame layouts identical and negotiating `[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]`.
///
/// This is the version a frame is built at by default, the highest a join offers and the
/// highest a session negotiates. [`MAX_FRAME_VERSION`] is what a decoder accepts.
pub const PROTOCOL_VERSION: u16 = 2;

/// Oldest wire protocol version accepted by this build (supports `N` and `N - 1`).
pub const MIN_SUPPORTED_PROTOCOL_VERSION: u16 = 1;

/// Newest frame version this build decodes, and encodes when a caller names it.
///
/// A v3 frame has the v2 layout, except that a `JoinRequest` ends with
/// `HostProbe::gpu_classes`. Nothing is framed at v3 by default and no session negotiates it:
/// a build limited to [`PROTOCOL_VERSION`] refuses a v3 frame header.
pub const MAX_FRAME_VERSION: u16 = 3;

/// Current fixed-layout persisted log record version.
pub const RECORD_VERSION: u16 = 1;

/// Oldest persisted log record version readable by this build.
///
/// Kept independent from [`MIN_SUPPORTED_PROTOCOL_VERSION`] so advancing wire
/// protocols never breaks decoding of historical persisted log records.
pub const MIN_SUPPORTED_RECORD_VERSION: u16 = 1;

/// Maximum permitted wire frame payload size (16 MiB), guarding decoders
/// against unbounded allocations on untrusted or corrupt headers.
pub const MAX_FRAME_PAYLOAD_LEN: u32 = 16 * 1024 * 1024;

/// Magic bytes framing worker and warden binary protocol messages (`"RVSP"`).
pub const FRAME_MAGIC: [u8; 4] = *b"RVSP";

/// Returns `true` if `version` is within the supported wire protocol window
/// `[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]`.
pub const fn is_supported_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_PROTOCOL_VERSION && version <= PROTOCOL_VERSION
}

/// Returns `true` if a frame of `version` can be decoded, or encoded on request:
/// `[MIN_SUPPORTED_PROTOCOL_VERSION, MAX_FRAME_VERSION]`.
pub const fn is_supported_frame_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_PROTOCOL_VERSION && version <= MAX_FRAME_VERSION
}

/// Returns `true` if `version` is within the supported persisted log record
/// window `[MIN_SUPPORTED_RECORD_VERSION, RECORD_VERSION]`.
pub const fn is_supported_record_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_RECORD_VERSION && version <= RECORD_VERSION
}

/// Negotiate the highest wire protocol version mutually supported by this build
/// and a peer advertising `[peer_min, peer_max]`.
///
/// Returns `None` if the peer range is inverted (`peer_min > peer_max`) or
/// disjoint from `[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]`.
pub const fn negotiate_protocol_version(peer_min: u16, peer_max: u16) -> Option<u16> {
    if peer_min > peer_max {
        return None;
    }
    let low = if peer_min > MIN_SUPPORTED_PROTOCOL_VERSION {
        peer_min
    } else {
        MIN_SUPPORTED_PROTOCOL_VERSION
    };
    let high = if peer_max < PROTOCOL_VERSION {
        peer_max
    } else {
        PROTOCOL_VERSION
    };
    if low <= high { Some(high) } else { None }
}

/// Errors produced when encoding or decoding fixed-layout records and protocol frames.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WireError {
    /// Input or output buffer is shorter than required.
    BufferTooShort { expected: usize, actual: usize },
    /// Frame header magic bytes do not match [`FRAME_MAGIC`].
    InvalidMagic([u8; 4]),
    /// Protocol or record version is outside the supported range.
    UnsupportedVersion(u16),
    /// Frame payload length exceeded [`MAX_FRAME_PAYLOAD_LEN`].
    FrameTooLarge { len: u32, max: u32 },
    /// Enum discriminant or tag value is unrecognized.
    InvalidDiscriminant { field: &'static str, value: u64 },
    /// Reserved bytes or flags bits were non-zero.
    NonZeroReserved(&'static str),
    /// String or variable-length field exceeded its wire bound or was invalid UTF-8.
    InvalidField(&'static str),
    /// Trailing unconsumed bytes remained after decoding a frame payload.
    TrailingBytes(usize),
}

impl core::fmt::Display for WireError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BufferTooShort { expected, actual } => {
                write!(
                    f,
                    "wire buffer too short: expected at least {expected} bytes, got {actual}"
                )
            }
            Self::InvalidMagic(m) => write!(f, "invalid frame magic: {m:?}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported wire version: {v}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "wire frame payload too large: {len} > {max}")
            }
            Self::InvalidDiscriminant { field, value } => {
                write!(f, "invalid discriminant for {field}: {value}")
            }
            Self::NonZeroReserved(field) => write!(f, "non-zero reserved bytes in {field}"),
            Self::InvalidField(field) => write!(f, "invalid wire field: {field}"),
            Self::TrailingBytes(n) => write!(f, "unexpected {n} trailing bytes in frame"),
        }
    }
}

impl std::error::Error for WireError {}
