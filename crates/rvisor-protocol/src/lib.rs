#![forbid(unsafe_code)]

//! Fixed-layout, versioned wire types and log records shared across rvisor tiers.
//!
//! Every hot-path record uses an explicit little-endian fixed-size binary layout
//! with zero implicit padding and a schema version field. Every wire protocol
//! carries a frame version header and refuses versions other than [`PROTOCOL_VERSION`].

pub mod console;
pub mod constraints;
pub mod data_grant;
pub mod exec;
mod gpu;
pub use gpu::{
    GpuAffinitySpec, GpuInterconnectTier, GpuKind, GpuTopologySummary, gpu_model_matches,
};
pub mod group;
pub use group::{
    DEFAULT_GROUP_MASTER_PORT, GROUP_MESH_DNS_SUFFIX, GroupFateSharing, GroupLocality,
    GroupPlacementMode, JOB_GROUP_SPEC_VERSION, JobGroupSpec, MAX_GROUP_NAME_LEN,
    MAX_GROUP_WORLD_SIZE, group_master_addr, group_member_alias, group_mesh_id,
    group_rendezvous_env, is_valid_group_name,
};
pub mod ids;
pub mod magic;
pub mod peer_auth;
pub mod placement_spec;
pub use placement_spec::{
    MAX_PLACEMENT_FALLBACK_REGIONS, MAX_PLACEMENT_GPU_CLASS_LEN, MAX_PLACEMENT_SPEC_BYTES,
    PLACEMENT_SPEC_VERSION, PlacementSpec,
};
pub mod records;
pub mod runtime;
pub mod runtime_exec_handle;
pub mod runtime_fs;
pub mod vivid_agent;
pub mod wire;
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
    DATA_GRANT_FIXED_HEADER_LEN, DATA_GRANT_HOLDER_SCHEME, DATA_GRANT_KIND_RANGE, DATA_GRANT_MAGIC,
    DATA_GRANT_OP_DELETE, DATA_GRANT_OP_READ, DATA_GRANT_OP_WRITE, DATA_GRANT_OPS_MASK,
    DATA_GRANT_SIGNATURE_LEN, DATA_GRANT_VERSION, DataGrant, DataGrantEntry,
    MAX_DATA_GRANT_AUDIENCE_LEN, MAX_DATA_GRANT_ENTRIES, MAX_DATA_GRANT_HOLDER_LEN,
    MAX_DATA_GRANT_LEN, MAX_DATA_GRANT_NAMESPACE_LEN, MAX_DATA_GRANT_SIGNED_LEN,
    MAX_DATA_OBJECT_KIND, MIN_DATA_OBJECT_KIND, is_valid_data_object_kind,
};

pub use exec::{
    DEFAULT_EXEC_TIMEOUT_MS, EXEC_REQUEST_WINDOW_MS, MAX_EXEC_ENTRIES, MAX_EXEC_OUTPUT_BYTES,
    MAX_EXEC_TIMEOUT_MS, RuntimeExec, RuntimeExecResult, WorkerExecRequest, WorkerExecResponse,
};
pub use ids::{
    Attempt, BlobClass, BlobId, BlobTag, CRON_FIRING_ID_DOMAIN, Digest, FencingToken,
    HashAlgorithm, IdTextError, JOB_ID_LOCAL_SHARD_BITS, JOB_ID_LOCAL_SHARD_MASK,
    JOB_ID_REGION_BITS, JobId, LeaderTerm, LeaseTerm, MAX_JOB_LOCAL_SHARD, MAX_JOB_REGION_ID,
    PlacementEpoch, PolicyId, ProjectId, RequestId, ShapeClassId, ShardId, WORKER_ID_TEXT_LEN,
    WORKER_ID_TEXT_PREFIX, WorkerId, WorkerIdText, deterministic_cron_firing_id, format_worker_id,
    pack_shard_id, parse_worker_id, shard_local_id, shard_region_id,
};
pub use records::{
    AffinityHint, CreateFlags, CreateMode, ExitReason, ExitRecord, JobCreateRequest, JobKind,
    JobRuntime, JobTier, MAX_MESH_MEMBERSHIPS, MESH_ID_BIT, PlacementKind, PlacementRecord,
    PreemptionOutcome, canonical_mesh_ids, validate_mesh_ids,
};
pub use runtime::{
    LifecycleEvent, MAX_AGENT_INFO_STRING_LEN, MAX_MAINTENANCE_TOKEN_LEN, MAX_QUIESCE_TIMEOUT_MS,
    RuntimeControlMessage, RuntimeMaintenanceKind, RuntimeMaintenanceNotice, RuntimeSnapshot,
    RuntimeSnapshotCommitted, RuntimeStartColdBoot, RuntimeStartFromManifest, RuntimeStatus,
    RuntimeTerminate,
};
pub use runtime_exec_handle::{
    MAX_EXEC_BUFFER_BYTES, MAX_EXEC_ERROR_LEN, MAX_EXEC_STDIN_BYTES, MAX_EXEC_STREAM_CHUNK_BYTES,
    RuntimeExecOutputSlice, RuntimeExecStart, RuntimeExecState, RuntimeExecStatus,
    RuntimeExecStreamEvent, RuntimeExecStreamKind,
};
pub use runtime_fs::{
    MAX_FS_CHUNK_BYTES, MAX_FS_DIR_ENTRIES, MAX_FS_NAME_BYTES, MAX_FS_PATH_BYTES,
    RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsRequest, RuntimeFsResponse, RuntimeFsStat,
    RuntimeFsWatchEvent, RuntimeFsWatchEventKind, validate_fs_path,
};
pub use worker::{
    AdmitDecision, AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, CancelRequest,
    CancelResponse, CancelStatus, ConsoleAttachRequest, ConsoleAttachResponse, ConsoleReadRequest,
    ConsoleReadResponse, ConsoleStatus, DrainRequest, DrainResponse, ExitReport, FrameHeader,
    HostArch, HostCapabilities, HostProbe, JobActivitySample, JobLimits, JoinRequest, JoinResponse,
    LeaseRenewRequest, LeaseRenewResponse, MAX_JOB_SERIES_POINTS, MAX_SEALED_SECRETS_BYTES,
    MAX_TELEMETRY_JOB_ACTIVITY, MAX_VIVID_CPU_TAG_LEN, MAX_VIVID_CPU_TAGS,
    MaintenanceNoticeRequest, MaintenanceNoticeResponse, MaintenanceNoticeStatus, ReadyOutcome,
    RefusalReason, ShardWatermark, SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotResponse,
    SnapshotStatus, SpawnAdmitReply, SpawnBatch, SpawnItem, SpawnMode, SpawnReadyEvent,
    SpawnSource, TelemetryBatch, TerminateRequest, TerminateResponse, TerminateStatus,
    WorkerExecHandleOp, WorkerExecHandleRequest, WorkerExecHandleResponse, WorkerExecHandleResult,
    WorkerFsOutcome, WorkerFsRequest, WorkerFsResponse, WorkerJobSeriesPoint,
    WorkerJobSeriesRequest, WorkerJobSeriesResponse, WorkerJobSeriesStatus, WorkerMessage,
    validate_vivid_cpu_tag, validate_vivid_cpu_tags,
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
/// Only version 7 is accepted on the wire; every frame — including `JoinRequest` (which always
/// carries `tunnel_addr` and `gpu_classes`), `SpawnBatch` (which always carries `runtime`,
/// `tenant_id`, `environment_id`, `mesh_ids`, and all `SpawnSource` variants), console messages,
/// exec messages, and warden control frames — is encoded at version 7, and any frame header with
/// a different version is refused with [`WireError::UnsupportedVersion`] before its payload is
/// inspected. Version 7 adds the GPU count and kind to each spawn item.
pub const PROTOCOL_VERSION: u16 = 7;

/// Current fixed-layout persisted log record version.
pub const RECORD_VERSION: u16 = 2;

/// Oldest persisted log record version readable by this build.
///
/// Only the current record encoding ([`RECORD_VERSION`]) is accepted; older
/// record versions (including version 1) are refused on decode and validation.
pub const MIN_SUPPORTED_RECORD_VERSION: u16 = 2;

/// Maximum permitted wire frame payload size (16 MiB), guarding decoders
/// against unbounded allocations on untrusted or corrupt headers.
pub const MAX_FRAME_PAYLOAD_LEN: u32 = 16 * 1024 * 1024;

/// Magic bytes framing worker and warden binary protocol messages (`"RVSP"`).
pub const FRAME_MAGIC: [u8; 4] = magic::FRAME_MAGIC;

/// Returns `true` if `version` equals [`PROTOCOL_VERSION`].
pub const fn is_supported_version(version: u16) -> bool {
    version == PROTOCOL_VERSION
}

/// Returns `true` if `version` is within the supported persisted log record
/// window `[MIN_SUPPORTED_RECORD_VERSION, RECORD_VERSION]`.
pub const fn is_supported_record_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_RECORD_VERSION && version <= RECORD_VERSION
}

/// Negotiate the wire protocol version mutually supported by this build
/// and a peer advertising `[peer_min, peer_max]`.
///
/// Returns `Some(PROTOCOL_VERSION)` if `peer_min <= peer_max` and `PROTOCOL_VERSION` lies
/// within `[peer_min, peer_max]`, or `None` otherwise.
pub const fn negotiate_protocol_version(peer_min: u16, peer_max: u16) -> Option<u16> {
    if peer_min <= peer_max && peer_min <= PROTOCOL_VERSION && PROTOCOL_VERSION <= peer_max {
        Some(PROTOCOL_VERSION)
    } else {
        None
    }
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
