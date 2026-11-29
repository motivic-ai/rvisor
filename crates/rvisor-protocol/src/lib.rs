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
    Attempt, BlobClass, BlobId, BlobTag, Digest, HashAlgorithm, LeaderTerm, LeaseTerm,
    PlacementEpoch, PolicyId, RequestId, SandboxId, ShapeClassId, ShardId, TenantId, WorkerId,
};
pub use records::{
    AffinityHint, CreateFlags, CreateMode, ExitReason, ExitRecord, JobTier, PlacementKind,
    PlacementRecord, PreemptionOutcome, SandboxCreateRequest,
};
pub use warden::{WardenControlMessage, WardenStartColdBoot, WardenStatus, WardenTerminate};
pub use worker::{
    AdmitDecision, CancelRequest, CancelResponse, CancelStatus, DrainRequest, DrainResponse,
    ExitReport, FrameHeader, HostArch, HostProbe, JoinRequest, JoinResponse, ReadyOutcome,
    RefusalReason, SandboxLimits, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnMode,
    SpawnReadyEvent, SpawnSource, TerminateRequest, TerminateResponse, TerminateStatus,
    WorkerMessage,
};

/// Current wire protocol version.
pub const PROTOCOL_VERSION: u16 = 1;

/// Oldest wire protocol version accepted by this build (supports `N` and `N - 1`).
pub const MIN_SUPPORTED_PROTOCOL_VERSION: u16 = 1;

/// Current fixed-layout log record version.
pub const RECORD_VERSION: u16 = 1;

/// Magic bytes framing worker and warden binary protocol messages (`"RVSP"`).
pub const FRAME_MAGIC: [u8; 4] = *b"RVSP";

/// Returns `true` if `version` is within the supported `[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]` window.
pub const fn is_supported_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_PROTOCOL_VERSION && version <= PROTOCOL_VERSION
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
