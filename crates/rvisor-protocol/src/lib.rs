#![forbid(unsafe_code)]

//! Fixed-layout, versioned wire types and log records shared across rvisor tiers.
//!
//! Every hot-path record uses an explicit little-endian fixed-size binary layout
//! with zero implicit padding and a schema version field. Every wire protocol
//! negotiates a version and supports versions `N` and `N - 1` as the protocol
//! evolves.

pub mod console;
pub mod constraints;
pub mod data_grant;
pub mod exec;
pub mod ids;
pub mod peer_auth;
pub mod records;
pub mod warden;
pub mod worker;

pub use constraints::{
    ATTACH_SESSION_ID_HEX_LEN, ATTACH_TICKET_QUERY_PARAM, AttachKind, AttachTargetKind,
    AttachTicketRequest, AttachTicketResponse, ConstraintError, GpuRequirement, GuestArch, GuestOs,
    JobSchedulingConstraints, LogicalRegion, MAX_CPU_CAPS, MAX_CPU_TOKEN_LEN, MAX_REGION_NAME_LEN,
    ResourceRange, SANDBOXES_PATH_PREFIX, VERSION_ENDPOINT_PATH, VersionInfo,
    X_RVISOR_BINARY_VERSION_HEADER, from_f32_score, validate_region_name, vcpus_f32_to_millis,
};
pub use data_grant::{
    DATA_GRANT_DOMAIN, DATA_GRANT_ENTRY_WIRE_LEN, DATA_GRANT_EPHEMERAL_KINDS_MASK,
    DATA_GRANT_FIXED_HEADER_LEN, DATA_GRANT_KIND_RANGE, DATA_GRANT_MAGIC, DATA_GRANT_OP_BIT0,
    DATA_GRANT_OP_BIT1, DATA_GRANT_OP_DELETE, DATA_GRANT_OPS_MASK, DATA_GRANT_SIGNATURE_LEN,
    DATA_GRANT_VERSION, DataGrant, DataGrantEntry, MAX_DATA_GRANT_AUDIENCE_LEN,
    MAX_DATA_GRANT_ENTRIES, MAX_DATA_GRANT_LEN, MAX_DATA_GRANT_NAMESPACE_LEN,
    MAX_DATA_GRANT_SIGNED_LEN, MAX_DATA_OBJECT_KIND, MIN_DATA_OBJECT_KIND,
    is_valid_data_object_kind,
};

pub use exec::{
    DEFAULT_EXEC_TIMEOUT_MS, EXEC_REQUEST_WINDOW_MS, MAX_EXEC_ENTRIES, MAX_EXEC_OUTPUT_BYTES,
    MAX_EXEC_TIMEOUT_MS, WardenExec, WardenExecResult, WorkerExecRequest, WorkerExecResponse,
};
pub use ids::{
    Attempt, BlobClass, BlobId, BlobTag, CRON_FIRING_ID_DOMAIN, Digest, HashAlgorithm, IdTextError,
    JOB_ID_LOCAL_SHARD_BITS, JOB_ID_LOCAL_SHARD_MASK, JOB_ID_REGION_BITS, JobId, LeaderTerm,
    LeaseTerm, MAX_JOB_LOCAL_SHARD, MAX_JOB_REGION_ID, PlacementEpoch, PolicyId, RequestId,
    ShapeClassId, ShardId, TenantId, WORKER_ID_TEXT_LEN, WORKER_ID_TEXT_PREFIX, WorkerId,
    WorkerIdText, deterministic_cron_firing_id, format_worker_id, pack_shard_id, parse_worker_id,
    shard_local_id, shard_region_id,
};
pub use records::{
    AffinityHint, CreateFlags, CreateMode, ExitReason, ExitRecord, JobCreateRequest, JobKind,
    JobRuntime, JobTier, PlacementKind, PlacementRecord, PreemptionOutcome,
};
pub use warden::{
    WardenControlMessage, WardenSnapshot, WardenSnapshotCommitted, WardenStartColdBoot,
    WardenStartFromManifest, WardenStatus, WardenTerminate,
};
pub use worker::{
    AdmitDecision, AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, CancelRequest,
    CancelResponse, CancelStatus, ConsoleAttachRequest, ConsoleAttachResponse, ConsoleReadRequest,
    ConsoleReadResponse, ConsoleStatus, DrainRequest, DrainResponse, ExitReport, FrameHeader,
    HostArch, HostProbe, JobLimits, JoinRequest, JoinResponse, LeaseRenewRequest,
    LeaseRenewResponse, ReadyOutcome, RefusalReason, ShardWatermark, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotResponse, SnapshotStatus, SpawnAdmitReply, SpawnBatch, SpawnItem,
    SpawnMode, SpawnReadyEvent, SpawnSource, TelemetryBatch, TerminateRequest, TerminateResponse,
    TerminateStatus, WorkerMessage,
};
pub use worker::{GpuClass, GpuSlotClass, MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES};

/// Single source of truth for the monotonic `vN` binary version across workspace binaries
/// (`rvisor-warden`, `rvisor-worker`, `rvisor-infra-*`, `rvisor` CLI, `rvisor-bench`).
pub const BINARY_VERSION: u64 = 1;

/// Canonical wire/HTTP tag corresponding to [`BINARY_VERSION`].
pub const BINARY_VERSION_TAG: &str = "v1";

/// Minimum and default requested/limit vCPU allocation in millicores (`0.125` vCPU).
pub const MIN_VCPU_MILLIS: u32 = 125;

/// Minimum and default requested/limit RAM allocation in MiB (`256 MiB`).
pub const MIN_RAM_MIB: u32 = 256;

/// Minimum and default root disk allocation in MiB (`10 GiB`).
pub const MIN_DISK_MIB: u64 = 10_240;

/// Default TTL in milliseconds for direct-attach tickets (`60 s`).
pub const DEFAULT_ATTACH_TICKET_TTL_MS: u64 = 60_000;

/// Current wire protocol version.
///
/// Version 2 adds M5 control-plane messages (`TelemetryBatch`, `LeaseRenew*`,
/// `Snapshot*`, and `WardenControlMessage::RenewLease*`) while keeping all v1
/// frame layouts identical and negotiating `[MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION]`.
///
/// Version 3 adds [`SpawnSource::Bare`] (source tag 2 of a spawn item), `SpawnItem::tenant_id`,
/// the console requests and replies (tags 19 to 22, [`ConsoleAttachRequest`]), and
/// [`WardenControlMessage::ConsoleResize`] (tag 114, sent over a worker-to-warden control session
/// only once both ends negotiated version >= 3 via `Hello`/`HelloAck`), and changes no other
/// layout. `tenant_id` and the console messages joined version 3 before any release; a build
/// from between #327 and them does not interoperate at version 3 with a build that has them.
///
/// [`SpawnSource::ImageBuild`] (source tag 3) and [`ExitReport::result`] are part of the current
/// layout with no version of their own; worker and control plane are updated together.
///
/// Guest exec messages (`WorkerMessage::Exec*` and `WardenControlMessage::Exec*`) travel under
/// `PROTOCOL_VERSION`: API, workers and wardens deploy together; there is no gate for a warden
/// that predates exec.
///
/// The rule for anything new: it is a new version, encoded and decoded only in a frame of that
/// version or above. On a session (worker to control plane, worker to warden) its sender uses it
/// only once both ends negotiated that version. A one-request connection that negotiates nothing
/// may carry it only if an older receiver, failing to decode it, closes that connection and nothing
/// else, and the sender reads that as "not supported": the console requests to a worker's
/// `--listen` port are the one such case (rollout rule at [`ConsoleAttachRequest`]).
pub const PROTOCOL_VERSION: u16 = 3;

/// Version of a frame built without naming one (`encode_frame`): one below
/// [`PROTOCOL_VERSION`], the newest that a peer at `N - 1` also reads.
///
/// A frame carries [`PROTOCOL_VERSION`] on a session only once its two ends negotiated it
/// (`JoinResponse`, `HelloAck`). Everything else sent before or without a negotiation (a
/// `JoinRequest` or `Hello`, a direct `TerminateRequest` to a worker's listen port, a warden's
/// replies) stays at or below this, so raising [`PROTOCOL_VERSION`] changes none of those bytes;
/// the exception is a request that exists only at a newer version, under the rule above.
pub const DEFAULT_FRAME_VERSION: u16 = PROTOCOL_VERSION - 1;

/// First version whose `SpawnBatch` may carry [`SpawnSource::Bare`].
pub const SPAWN_BARE_PROTOCOL_VERSION: u16 = 3;

/// First version whose `SpawnItem` carries `tenant_id` (a `u64` after `deadline_unix_ms`).
pub const SPAWN_TENANT_PROTOCOL_VERSION: u16 = 3;

/// First version that carries the console messages ([`ConsoleAttachRequest`],
/// [`WardenControlMessage::ConsoleResize`], and the rest).
pub const CONSOLE_PROTOCOL_VERSION: u16 = 3;

/// Oldest wire protocol version accepted by this build (supports `N` and `N - 1`).
pub const MIN_SUPPORTED_PROTOCOL_VERSION: u16 = 1;

/// Frame version of a `JoinRequest` that ends with `HostProbe::gpu_classes`.
///
/// It is above [`PROTOCOL_VERSION`] on purpose. No frame is built at it unless the sender
/// names it, no session negotiates it, and `JoinRequest` is the only message that has it. It
/// is not 3: that is the session version of [`SpawnSource::Bare`], where a join keeps the v2
/// layout.
///
/// Only [`FrameHeader::decode_worker`] passes such a header; `FrameHeader::decode`, the
/// warden channel and every reader built before this constant refuse it. A sender must expect
/// an old peer to drop the connection at the header with the payload unread, which the sender
/// usually sees as a connection reset rather than a clean close, and must fall back to the
/// default framing on either.
pub const JOIN_GPU_CLASSES_VERSION: u16 = 4;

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
