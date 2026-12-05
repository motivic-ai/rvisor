//! Versioned binary framed RPC protocol for the request log client/server interface.
//!
//! Uses a distinct 4-byte frame magic (`b"RVSC"`) separate from the worker
//! protocol's `b"RVSP"` magic so a colocated `rvisor-infra-scheduler` can
//! multiplex worker connections and log client requests on a single TCP listener
//! by reading the leading 4 magic bytes.

use std::fmt;
use std::io::{Read, Write};

use rvisor_protocol::{
    Attempt, BlobId, Digest, ExitReason, ExitRecord, GpuClass, HostArch, JobCreateRequest,
    JobGroupSpec, JobId, JobRuntime, JobTier, LeaderTerm, LeaseTerm, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, ProjectId, ShardId, WireError, WorkerId,
};

use crate::log::{
    CreateOutcome, ExitOutcome, JobGroupMemberStatus, JobGroupState, JobState, LiveJobRoot,
    PlacementOutcome, ShardStateMachineVersion,
};

/// 4-byte magic framing internal log client/server RPC messages (`"RVSC"`).
pub const CONTROL_FRAME_MAGIC: [u8; 4] = rvisor_protocol::magic::CONTROL_FRAME_MAGIC;

/// Current internal log RPC protocol version.
///
/// Version 2 carries v2 fixed-layout log records (256-byte `JobCreateRequest`) and
/// `WorkerSummary::tunnel_addr`; version 1 is refused.
pub const CONTROL_PROTOCOL_VERSION: u16 = 2;

/// Oldest internal log RPC protocol version accepted by this build.
pub const MIN_SUPPORTED_CONTROL_PROTOCOL_VERSION: u16 = 2;

/// Maximum permitted frame payload size (16 MiB) on both encode and decode.
pub const MAX_CONTROL_FRAME_PAYLOAD: u32 = 16 * 1024 * 1024;

/// Returns `true` if `version` is within the supported control RPC version window.
pub const fn is_supported_control_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_CONTROL_PROTOCOL_VERSION && version <= CONTROL_PROTOCOL_VERSION
}

/// Errors produced when reading or writing framed control-plane RPC messages on a stream.
#[derive(Debug)]
pub enum RpcError {
    /// Underlying stream I/O error.
    Io(std::io::Error),
    /// Frame encoding or decoding error.
    Wire(WireError),
    /// Frame payload exceeded [`MAX_CONTROL_FRAME_PAYLOAD`].
    FrameTooLarge { len: u32, max: u32 },
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "control rpc io error: {e}"),
            Self::Wire(e) => write!(f, "control rpc wire error: {e}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "control rpc frame payload too large: {len} > {max}")
            }
        }
    }
}

impl std::error::Error for RpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Wire(e) => Some(e),
            Self::FrameTooLarge { .. } => None,
        }
    }
}

impl From<std::io::Error> for RpcError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WireError> for RpcError {
    fn from(err: WireError) -> Self {
        match err {
            WireError::FrameTooLarge { len, max } => Self::FrameTooLarge { len, max },
            other => Self::Wire(other),
        }
    }
}

/// Fixed 20-byte frame header preceding every [`ControlMessage`].
///
/// Layout (little-endian):
/// - `0..4`: `CONTROL_FRAME_MAGIC` (`b"RVSC"`)
/// - `4..6`: `version: u16`
/// - `6..8`: `msg_type: u16`
/// - `8..12`: `payload_len: u32`
/// - `12..20`: `correlation_id: u64`
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ControlFrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl ControlFrameHeader {
    /// Fixed wire size in bytes.
    pub const WIRE_LEN: usize = 20;

    /// Encode this header into a fixed 20-byte little-endian array.
    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&CONTROL_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    /// Decode a 20-byte header from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().unwrap();
        let rest: [u8; 16] = bytes[4..20].try_into().unwrap();
        Self::decode_after_magic(magic, &rest)
    }

    /// Decode a header when the leading 4-byte magic has already been read for multiplexing.
    pub fn decode_after_magic(magic: [u8; 4], rest: &[u8; 16]) -> Result<Self, WireError> {
        if magic != CONTROL_FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(rest[0..2].try_into().unwrap());
        if !is_supported_control_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        Ok(Self {
            version,
            msg_type: u16::from_le_bytes(rest[2..4].try_into().unwrap()),
            payload_len: u32::from_le_bytes(rest[4..8].try_into().unwrap()),
            correlation_id: u64::from_le_bytes(rest[8..16].try_into().unwrap()),
        })
    }
}

/// Pending create or resume item returned by [`ControlMessage::PollPendingCreatesReply`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingCreate {
    pub job_id: JobId,
    pub log_index: u64,
    pub request: JobCreateRequest,
    pub next_epoch: PlacementEpoch,
}

/// Summary row returned in [`ControlMessage::ListJobsReply`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobSummary {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub runtime: JobRuntime,
    pub tier: JobTier,
    pub preemption_outcome: PreemptionOutcome,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub state: JobState,
    pub worker_id: WorkerId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub control_endpoint: String,
    pub exit_code: Option<i32>,
    pub exit_reason: Option<ExitReason>,
}

/// Summary row registered in the log server worker directory and returned in
/// [`ControlMessage::ListWorkersReply`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerSummary {
    pub worker_id: WorkerId,
    pub identity: String,
    /// Verified SPIFFE URI (`spiffe://<trust_domain>/...`) extracted from the worker's
    /// mTLS X.509-SVID at scheduler join, or empty when the worker joined without mTLS.
    pub spiffe_uri: String,
    pub listen_addr: String,
    pub tunnel_addr: String,
    pub arch: HostArch,
    pub lease_term: LeaseTerm,
    pub total_cpu_millis: u32,
    pub free_cpu_millis: u32,
    pub total_memory_mib: u32,
    pub free_memory_mib: u32,
    pub reclaimable: bool,
    pub draining: bool,
    pub active_jobs: u32,
}

/// All log client/server RPC messages framed with [`ControlFrameHeader`] (`"RVSC"`).
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum ControlMessage {
    Ping,
    Pong {
        shard_id: ShardId,
        leader_term: LeaderTerm,
        log_index: u64,
    },
    Ack,
    AppendCreate {
        leader_term: Option<LeaderTerm>,
        request: JobCreateRequest,
        now_unix_ms: u64,
    },
    AppendCreateReply {
        outcome: Option<CreateOutcome>,
        error: Option<String>,
    },
    AppendPlacement {
        leader_term: LeaderTerm,
        record: PlacementRecord,
    },
    AppendPlacementReply {
        outcome: Option<PlacementOutcome>,
        error: Option<String>,
    },
    AppendExit {
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    },
    AppendExitReply {
        outcome: Option<ExitOutcome>,
        error: Option<String>,
    },
    PollPendingCreates {
        after_log_index: u64,
        wait_ms: u64,
    },
    PollPendingCreatesReply {
        log_index: u64,
        leader_term: LeaderTerm,
        items: Vec<PendingCreate>,
    },
    ReportReady {
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        ready: bool,
        control_endpoint: String,
        error_code: i32,
        error_message: String,
    },
    WaitReady {
        job_id: JobId,
        wait_ms: u64,
    },
    WaitReadyReply {
        found: bool,
        job_id: JobId,
        state: JobState,
        placement: Option<PlacementRecord>,
        ready: bool,
        control_endpoint: String,
        failed_code: i32,
        failed_message: String,
        exit: Option<ExitRecord>,
        exit_count: u64,
    },
    QueryJob {
        job_id: JobId,
    },
    QueryJobReply {
        found: bool,
        job_id: JobId,
        state: JobState,
        create_request: Option<JobCreateRequest>,
        placement: Option<PlacementRecord>,
        ready: bool,
        control_endpoint: String,
        failed_code: i32,
        failed_message: String,
        exit: Option<ExitRecord>,
        exit_count: u64,
        last_snapshot: Option<Digest>,
        last_snapshot_incarnation: u64,
        incarnation: u64,
        result: Option<BlobId>,
    },
    ListJobs,
    ListJobsReply {
        jobs: Vec<JobSummary>,
    },
    RegisterWorker {
        worker: WorkerSummary,
    },
    UnregisterWorker {
        worker_id: WorkerId,
    },
    ListWorkers,
    ListWorkersReply {
        workers: Vec<WorkerSummary>,
    },
    LiveJobRoots,
    LiveJobRootsReply {
        roots: Vec<LiveJobRoot>,
    },
    /// `manifest` is a committed snapshot of `job_id`; the job's tenant owns it.
    /// An N-1 log server closes the connection on messages 25 to 28, so an API front fails
    /// closed (503) against it.
    RecordManifestOwner {
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    },
    RecordManifestOwnerReply {
        error: Option<String>,
    },
    ManifestOwned {
        tenant_id: ProjectId,
        manifest: Digest,
    },
    ManifestOwnedReply {
        owned: bool,
    },
    /// Query the shard's supported and effective state-machine versions.
    GetShardCapabilities,
    ShardCapabilitiesReply {
        supported_version: ShardStateMachineVersion,
        effective_version: ShardStateMachineVersion,
    },
    /// Remove `(tenant_id, manifest)` ownership and clear `last_snapshot` on matching jobs
    /// of `tenant_id` so the manifest stops being a registry GC root.
    RemoveManifestOwner {
        tenant_id: ProjectId,
        manifest: Digest,
    },
    RemoveManifestOwnerReply {
        removed: bool,
        error: Option<String>,
    },
    /// Query the shard identity, create request, placement, and hosting worker of `job_id`
    /// in one round trip (Issue #2247).
    QueryJobLocation {
        job_id: JobId,
    },
    QueryJobLocationReply {
        shard_id: ShardId,
        found: bool,
        job_id: JobId,
        incarnation: u64,
        create_request: Option<JobCreateRequest>,
        placement: Option<PlacementRecord>,
        worker: Option<WorkerSummary>,
    },
    /// Record the exact [`GpuClass`] of a live GPU job once placed/ready on a worker (#1778).
    RecordJobGpuClass {
        job_id: JobId,
        gpu_class: GpuClass,
    },
    /// Record the exact [`GpuClass`] captured for a GPU snapshot manifest (#1778).
    RecordSnapshotGpuClass {
        manifest: Digest,
        gpu_class: GpuClass,
    },
    /// Query the exact [`GpuClass`] recorded for a GPU snapshot manifest (#1778).
    QuerySnapshotGpuClass {
        manifest: Digest,
    },
    QuerySnapshotGpuClassReply {
        gpu_class: Option<GpuClass>,
    },
    /// Query all home network IDs and mesh IDs hosted by live placements on `worker_identity` (#2352).
    QueryWorkerNetworks {
        worker_identity: String,
    },
    QueryWorkerNetworksReply {
        network_ids: Vec<u64>,
        mesh_ids: Vec<u64>,
    },
    /// Durably register a `JobGroup` and its ordered member `JobId`s (`#2901`).
    RegisterGroup {
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    },
    RegisterGroupReply {
        error: Option<String>,
    },
    /// Query a registered `JobGroup` and its live member statuses (`#2901`).
    GetGroup {
        group_id: u64,
    },
    GetGroupReply {
        group: Option<JobGroupState>,
    },
    /// List registered `JobGroup`s, optionally filtered by `tenant_id` (`#2901`).
    ListGroups {
        tenant_id: Option<ProjectId>,
    },
    ListGroupsReply {
        groups: Vec<JobGroupState>,
    },
    /// Durably remove a registered `JobGroup` (`#2901`).
    RemoveGroup {
        group_id: u64,
    },
    RemoveGroupReply {
        removed: bool,
        error: Option<String>,
    },
    /// Record the baked Vivid CPU generation tag and fail-closed `machine_view_digest`
    /// captured for a Vivid snapshot manifest (`#2156`).
    RecordSnapshotVividView {
        manifest: Digest,
        cpu_tag: Option<String>,
        machine_view_digest: Digest,
    },
    /// Query the baked Vivid compatibility metadata for a Vivid snapshot manifest (`#2156`).
    QuerySnapshotVividView {
        manifest: Digest,
    },
    QuerySnapshotVividViewReply {
        found: bool,
        cpu_tag: Option<String>,
        machine_view_digest: Digest,
    },
    /// Server-side error reply (for example `NotLeader` with a `leader_rpc=<addr>` hint,
    /// `NodeStopped`, or linearizable-read timeout) for RPCs whose normal reply variant has
    /// no inline error field.
    Error {
        message: String,
    },
}

impl ControlMessage {
    const MSG_PING: u16 = 1;
    const MSG_PONG: u16 = 2;
    const MSG_ACK: u16 = 3;
    const MSG_APPEND_CREATE: u16 = 4;
    const MSG_APPEND_CREATE_REPLY: u16 = 5;
    const MSG_APPEND_PLACEMENT: u16 = 6;
    const MSG_APPEND_PLACEMENT_REPLY: u16 = 7;
    const MSG_APPEND_EXIT: u16 = 8;
    const MSG_APPEND_EXIT_REPLY: u16 = 9;
    const MSG_POLL_PENDING_CREATES: u16 = 10;
    const MSG_POLL_PENDING_CREATES_REPLY: u16 = 11;
    const MSG_REPORT_READY: u16 = 12;
    const MSG_WAIT_READY: u16 = 13;
    const MSG_WAIT_READY_REPLY: u16 = 14;
    const MSG_QUERY_JOB: u16 = 15;
    const MSG_QUERY_JOB_REPLY: u16 = 16;
    const MSG_LIST_JOBS: u16 = 17;
    const MSG_LIST_JOBS_REPLY: u16 = 18;
    const MSG_REGISTER_WORKER: u16 = 19;
    const MSG_UNREGISTER_WORKER: u16 = 20;
    const MSG_LIST_WORKERS: u16 = 21;
    const MSG_LIST_WORKERS_REPLY: u16 = 22;
    const MSG_LIVE_JOB_ROOTS: u16 = 23;
    const MSG_LIVE_JOB_ROOTS_REPLY: u16 = 24;
    const MSG_RECORD_MANIFEST_OWNER: u16 = 25;
    const MSG_RECORD_MANIFEST_OWNER_REPLY: u16 = 26;
    const MSG_MANIFEST_OWNED: u16 = 27;
    const MSG_MANIFEST_OWNED_REPLY: u16 = 28;
    const MSG_GET_SHARD_CAPABILITIES: u16 = 29;
    const MSG_SHARD_CAPABILITIES_REPLY: u16 = 30;
    const MSG_REMOVE_MANIFEST_OWNER: u16 = 31;
    const MSG_REMOVE_MANIFEST_OWNER_REPLY: u16 = 32;
    const MSG_ERROR: u16 = 33;
    const MSG_QUERY_JOB_LOCATION: u16 = 34;
    const MSG_QUERY_JOB_LOCATION_REPLY: u16 = 35;
    const MSG_RECORD_JOB_GPU_CLASS: u16 = 36;
    const MSG_RECORD_SNAPSHOT_GPU_CLASS: u16 = 37;
    const MSG_QUERY_SNAPSHOT_GPU_CLASS: u16 = 38;
    const MSG_QUERY_SNAPSHOT_GPU_CLASS_REPLY: u16 = 39;
    const MSG_QUERY_WORKER_NETWORKS: u16 = 40;
    const MSG_QUERY_WORKER_NETWORKS_REPLY: u16 = 41;
    const MSG_REGISTER_GROUP: u16 = 42;
    const MSG_REGISTER_GROUP_REPLY: u16 = 43;
    const MSG_GET_GROUP: u16 = 44;
    const MSG_GET_GROUP_REPLY: u16 = 45;
    const MSG_LIST_GROUPS: u16 = 46;
    const MSG_LIST_GROUPS_REPLY: u16 = 47;
    const MSG_REMOVE_GROUP: u16 = 48;
    const MSG_REMOVE_GROUP_REPLY: u16 = 49;
    const MSG_RECORD_SNAPSHOT_VIVID_VIEW: u16 = 50;
    const MSG_QUERY_SNAPSHOT_VIVID_VIEW: u16 = 51;
    const MSG_QUERY_SNAPSHOT_VIVID_VIEW_REPLY: u16 = 52;

    /// Encode this message with a versioned [`ControlFrameHeader`] into a byte vector.
    ///
    /// Rejects payloads exceeding [`MAX_CONTROL_FRAME_PAYLOAD`] without double-allocating.
    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        let mut payload = vec![0u8; ControlFrameHeader::WIRE_LEN];
        let check_frame_cap = |buf: &[u8]| -> Result<(), WireError> {
            let cur = buf.len().saturating_sub(ControlFrameHeader::WIRE_LEN);
            if cur > MAX_CONTROL_FRAME_PAYLOAD as usize {
                let len = u32::try_from(cur).unwrap_or(u32::MAX);
                return Err(WireError::FrameTooLarge {
                    len,
                    max: MAX_CONTROL_FRAME_PAYLOAD,
                });
            }
            Ok(())
        };
        let msg_type = match self {
            Self::Ping => Self::MSG_PING,
            Self::Pong {
                shard_id,
                leader_term,
                log_index,
            } => {
                put_u16(&mut payload, *shard_id);
                put_u64(&mut payload, leader_term.0);
                put_u64(&mut payload, *log_index);
                Self::MSG_PONG
            }
            Self::Ack => Self::MSG_ACK,
            Self::AppendCreate {
                leader_term,
                request,
                now_unix_ms,
            } => {
                match leader_term {
                    None => payload.push(0),
                    Some(term) => {
                        payload.push(1);
                        put_u64(&mut payload, term.0);
                    }
                }
                payload.extend_from_slice(&request.encode()?);
                put_u64(&mut payload, *now_unix_ms);
                Self::MSG_APPEND_CREATE
            }
            Self::AppendCreateReply { outcome, error } => {
                match outcome {
                    None => payload.push(0),
                    Some(out) => {
                        payload.push(1);
                        payload.extend_from_slice(&out.job_id.to_le_bytes());
                        payload.push(u8::from(out.deduplicated));
                        put_u64(&mut payload, out.log_index);
                    }
                }
                put_opt_str(&mut payload, error.as_deref())?;
                Self::MSG_APPEND_CREATE_REPLY
            }
            Self::AppendPlacement {
                leader_term,
                record,
            } => {
                put_u64(&mut payload, leader_term.0);
                payload.extend_from_slice(&record.encode()?);
                Self::MSG_APPEND_PLACEMENT
            }
            Self::AppendPlacementReply { outcome, error } => {
                match outcome {
                    None => payload.push(0),
                    Some(out) => {
                        payload.push(1);
                        payload.extend_from_slice(&out.record.encode()?);
                        put_u64(&mut payload, out.next_epoch.0);
                        put_u64(&mut payload, out.log_index);
                    }
                }
                put_opt_str(&mut payload, error.as_deref())?;
                Self::MSG_APPEND_PLACEMENT_REPLY
            }
            Self::AppendExit {
                leader_term,
                record,
                result,
            } => {
                put_u64(&mut payload, leader_term.0);
                payload.extend_from_slice(&record.encode()?);
                put_opt_blob_id(&mut payload, *result);
                Self::MSG_APPEND_EXIT
            }
            Self::AppendExitReply { outcome, error } => {
                match outcome {
                    None => payload.push(0),
                    Some(ExitOutcome::Recorded {
                        record,
                        exit_count,
                        log_index,
                    }) => {
                        payload.push(1);
                        payload.extend_from_slice(&record.encode()?);
                        put_u64(&mut payload, *exit_count);
                        put_u64(&mut payload, *log_index);
                    }
                    Some(ExitOutcome::Deduplicated { record, exit_count }) => {
                        payload.push(2);
                        payload.extend_from_slice(&record.encode()?);
                        put_u64(&mut payload, *exit_count);
                    }
                    Some(ExitOutcome::NonTerminalMoved { record }) => {
                        payload.push(3);
                        payload.extend_from_slice(&record.encode()?);
                    }
                }
                put_opt_str(&mut payload, error.as_deref())?;
                Self::MSG_APPEND_EXIT_REPLY
            }
            Self::PollPendingCreates {
                after_log_index,
                wait_ms,
            } => {
                put_u64(&mut payload, *after_log_index);
                put_u64(&mut payload, *wait_ms);
                Self::MSG_POLL_PENDING_CREATES
            }
            Self::PollPendingCreatesReply {
                log_index,
                leader_term,
                items,
            } => {
                put_u64(&mut payload, *log_index);
                put_u64(&mut payload, leader_term.0);
                let count = u32::try_from(items.len())
                    .map_err(|_| WireError::InvalidField("poll_pending_creates_reply.len"))?;
                put_u32(&mut payload, count);
                for item in items {
                    payload.extend_from_slice(&item.job_id.to_le_bytes());
                    put_u64(&mut payload, item.log_index);
                    payload.extend_from_slice(&item.request.encode()?);
                    put_u64(&mut payload, item.next_epoch.0);
                    check_frame_cap(&payload)?;
                }
                Self::MSG_POLL_PENDING_CREATES_REPLY
            }
            Self::ReportReady {
                job_id,
                attempt,
                epoch,
                ready,
                control_endpoint,
                error_code,
                error_message,
            } => {
                payload.extend_from_slice(&job_id.to_le_bytes());
                put_u32(&mut payload, attempt.0);
                put_u64(&mut payload, epoch.0);
                payload.push(u8::from(*ready));
                put_str(&mut payload, control_endpoint)?;
                payload.extend_from_slice(&error_code.to_le_bytes());
                put_str(&mut payload, error_message)?;
                Self::MSG_REPORT_READY
            }
            Self::WaitReady { job_id, wait_ms } => {
                payload.extend_from_slice(&job_id.to_le_bytes());
                put_u64(&mut payload, *wait_ms);
                Self::MSG_WAIT_READY
            }
            Self::WaitReadyReply {
                found,
                job_id,
                state,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
            } => {
                payload.push(u8::from(*found));
                payload.extend_from_slice(&job_id.to_le_bytes());
                payload.push(*state as u8);
                match placement {
                    None => payload.push(0),
                    Some(p) => {
                        payload.push(1);
                        payload.extend_from_slice(&p.encode()?);
                    }
                }
                payload.push(u8::from(*ready));
                put_str(&mut payload, control_endpoint)?;
                payload.extend_from_slice(&failed_code.to_le_bytes());
                put_str(&mut payload, failed_message)?;
                match exit {
                    None => payload.push(0),
                    Some(e) => {
                        payload.push(1);
                        payload.extend_from_slice(&e.encode()?);
                    }
                }
                put_u64(&mut payload, *exit_count);
                Self::MSG_WAIT_READY_REPLY
            }
            Self::QueryJob { job_id } => {
                payload.extend_from_slice(&job_id.to_le_bytes());
                Self::MSG_QUERY_JOB
            }
            Self::QueryJobReply {
                found,
                job_id,
                state,
                create_request,
                placement,
                ready,
                control_endpoint,
                failed_code,
                failed_message,
                exit,
                exit_count,
                last_snapshot,
                last_snapshot_incarnation,
                incarnation,
                result,
            } => {
                payload.push(u8::from(*found));
                payload.extend_from_slice(&job_id.to_le_bytes());
                payload.push(*state as u8);
                match create_request {
                    None => payload.push(0),
                    Some(req) => {
                        payload.push(1);
                        payload.extend_from_slice(&req.encode()?);
                    }
                }
                match placement {
                    None => payload.push(0),
                    Some(p) => {
                        payload.push(1);
                        payload.extend_from_slice(&p.encode()?);
                    }
                }
                payload.push(u8::from(*ready));
                put_str(&mut payload, control_endpoint)?;
                payload.extend_from_slice(&failed_code.to_le_bytes());
                put_str(&mut payload, failed_message)?;
                match exit {
                    None => payload.push(0),
                    Some(e) => {
                        payload.push(1);
                        payload.extend_from_slice(&e.encode()?);
                    }
                }
                put_u64(&mut payload, *exit_count);
                match last_snapshot {
                    None => {
                        if *last_snapshot_incarnation != 0 {
                            return Err(WireError::InvalidField(
                                "query_job_reply.last_snapshot_incarnation",
                            ));
                        }
                        payload.push(0);
                    }
                    Some(digest) => {
                        if *last_snapshot_incarnation == 0
                            || *last_snapshot_incarnation > *incarnation
                        {
                            return Err(WireError::InvalidField(
                                "query_job_reply.last_snapshot_incarnation",
                            ));
                        }
                        payload.push(1);
                        payload.extend_from_slice(digest);
                        put_u64(&mut payload, *last_snapshot_incarnation);
                    }
                }
                put_u64(&mut payload, *incarnation);
                put_opt_blob_id(&mut payload, *result);
                Self::MSG_QUERY_JOB_REPLY
            }
            Self::ListJobs => Self::MSG_LIST_JOBS,
            Self::ListJobsReply { jobs } => {
                let count = u32::try_from(jobs.len())
                    .map_err(|_| WireError::InvalidField("list_jobs.len"))?;
                put_u32(&mut payload, count);
                for s in jobs {
                    payload.extend_from_slice(&s.job_id.to_le_bytes());
                    put_u64(&mut payload, s.tenant_id);
                    payload.push(s.runtime as u8);
                    payload.push(s.tier as u8);
                    payload.push(s.preemption_outcome as u8);
                    put_u32(&mut payload, s.cpu_millis);
                    put_u32(&mut payload, s.memory_mib);
                    payload.push(s.state as u8);
                    put_u64(&mut payload, s.worker_id);
                    put_u32(&mut payload, s.attempt.0);
                    put_u64(&mut payload, s.epoch.0);
                    put_str(&mut payload, &s.control_endpoint)?;
                    match s.exit_code {
                        None => payload.push(0),
                        Some(code) => {
                            payload.push(1);
                            payload.extend_from_slice(&code.to_le_bytes());
                        }
                    }
                    match s.exit_reason {
                        None => payload.push(0),
                        Some(reason) => {
                            payload.push(1);
                            payload.push(reason as u8);
                        }
                    }
                    check_frame_cap(&payload)?;
                }
                Self::MSG_LIST_JOBS_REPLY
            }
            Self::RegisterWorker { worker } => {
                encode_worker_summary(&mut payload, worker)?;
                Self::MSG_REGISTER_WORKER
            }
            Self::UnregisterWorker { worker_id } => {
                put_u64(&mut payload, *worker_id);
                Self::MSG_UNREGISTER_WORKER
            }
            Self::ListWorkers => Self::MSG_LIST_WORKERS,
            Self::ListWorkersReply { workers } => {
                let count = u32::try_from(workers.len())
                    .map_err(|_| WireError::InvalidField("list_workers.len"))?;
                put_u32(&mut payload, count);
                for w in workers {
                    encode_worker_summary(&mut payload, w)?;
                    check_frame_cap(&payload)?;
                }
                Self::MSG_LIST_WORKERS_REPLY
            }
            Self::LiveJobRoots => Self::MSG_LIVE_JOB_ROOTS,
            Self::LiveJobRootsReply { roots } => {
                let count = u32::try_from(roots.len())
                    .map_err(|_| WireError::InvalidField("live_job_roots.len"))?;
                put_u32(&mut payload, count);
                for r in roots {
                    payload.extend_from_slice(&r.job_id.to_le_bytes());
                    put_opt_blob_id(&mut payload, r.manifest_blob);
                    put_opt_blob_id(&mut payload, r.spec_blob);
                    put_opt_blob_id(&mut payload, r.result_blob);
                    check_frame_cap(&payload)?;
                }
                Self::MSG_LIVE_JOB_ROOTS_REPLY
            }
            Self::RecordManifestOwner {
                job_id,
                manifest,
                capture_incarnation,
            } => {
                payload.extend_from_slice(&job_id.to_le_bytes());
                payload.extend_from_slice(manifest);
                payload.extend_from_slice(&capture_incarnation.to_le_bytes());
                Self::MSG_RECORD_MANIFEST_OWNER
            }
            Self::RecordManifestOwnerReply { error } => {
                put_opt_str(&mut payload, error.as_deref())?;
                Self::MSG_RECORD_MANIFEST_OWNER_REPLY
            }
            Self::ManifestOwned {
                tenant_id,
                manifest,
            } => {
                put_u64(&mut payload, *tenant_id);
                payload.extend_from_slice(manifest);
                Self::MSG_MANIFEST_OWNED
            }
            Self::ManifestOwnedReply { owned } => {
                payload.push(u8::from(*owned));
                Self::MSG_MANIFEST_OWNED_REPLY
            }
            Self::GetShardCapabilities => Self::MSG_GET_SHARD_CAPABILITIES,
            Self::ShardCapabilitiesReply {
                supported_version,
                effective_version,
            } => {
                put_u16(&mut payload, *supported_version);
                put_u16(&mut payload, *effective_version);
                Self::MSG_SHARD_CAPABILITIES_REPLY
            }
            Self::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => {
                put_u64(&mut payload, *tenant_id);
                payload.extend_from_slice(manifest);
                Self::MSG_REMOVE_MANIFEST_OWNER
            }
            Self::RemoveManifestOwnerReply { removed, error } => {
                payload.push(u8::from(*removed));
                put_opt_str(&mut payload, error.as_deref())?;
                Self::MSG_REMOVE_MANIFEST_OWNER_REPLY
            }
            Self::QueryJobLocation { job_id } => {
                payload.extend_from_slice(&job_id.to_le_bytes());
                Self::MSG_QUERY_JOB_LOCATION
            }
            Self::QueryJobLocationReply {
                shard_id,
                found,
                job_id,
                incarnation,
                create_request,
                placement,
                worker,
            } => {
                if !*found
                    && (*incarnation != 0
                        || create_request.is_some()
                        || placement.is_some()
                        || worker.is_some())
                {
                    return Err(WireError::InvalidField("query_job_location_reply.found"));
                }
                if *found && create_request.is_none() {
                    return Err(WireError::InvalidField(
                        "query_job_location_reply.create_request",
                    ));
                }
                if placement.is_none() && worker.is_some() {
                    return Err(WireError::InvalidField("query_job_location_reply.worker"));
                }
                if let (Some(p), Some(w)) = (placement, worker)
                    && w.worker_id != p.worker_id
                {
                    return Err(WireError::InvalidField(
                        "query_job_location_reply.worker_id",
                    ));
                }
                put_u16(&mut payload, *shard_id);
                payload.push(u8::from(*found));
                payload.extend_from_slice(&job_id.to_le_bytes());
                put_u64(&mut payload, *incarnation);
                match create_request {
                    None => payload.push(0),
                    Some(req) => {
                        payload.push(1);
                        payload.extend_from_slice(&req.encode()?);
                    }
                }
                match placement {
                    None => payload.push(0),
                    Some(p) => {
                        payload.push(1);
                        payload.extend_from_slice(&p.encode()?);
                    }
                }
                match worker {
                    None => payload.push(0),
                    Some(w) => {
                        payload.push(1);
                        encode_worker_summary(&mut payload, w)?;
                    }
                }
                Self::MSG_QUERY_JOB_LOCATION_REPLY
            }
            Self::RecordJobGpuClass { job_id, gpu_class } => {
                payload.extend_from_slice(&job_id.to_le_bytes());
                encode_gpu_class(&mut payload, gpu_class)?;
                Self::MSG_RECORD_JOB_GPU_CLASS
            }
            Self::RecordSnapshotGpuClass {
                manifest,
                gpu_class,
            } => {
                payload.extend_from_slice(manifest);
                encode_gpu_class(&mut payload, gpu_class)?;
                Self::MSG_RECORD_SNAPSHOT_GPU_CLASS
            }
            Self::QuerySnapshotGpuClass { manifest } => {
                payload.extend_from_slice(manifest);
                Self::MSG_QUERY_SNAPSHOT_GPU_CLASS
            }
            Self::QuerySnapshotGpuClassReply { gpu_class } => {
                match gpu_class {
                    None => payload.push(0),
                    Some(gc) => {
                        payload.push(1);
                        encode_gpu_class(&mut payload, gc)?;
                    }
                }
                Self::MSG_QUERY_SNAPSHOT_GPU_CLASS_REPLY
            }
            Self::QueryWorkerNetworks { worker_identity } => {
                put_str(&mut payload, worker_identity)?;
                Self::MSG_QUERY_WORKER_NETWORKS
            }
            Self::QueryWorkerNetworksReply {
                network_ids,
                mesh_ids,
            } => {
                let net_count = u32::try_from(network_ids.len())
                    .map_err(|_| WireError::InvalidField("query_worker_networks_reply.nets"))?;
                put_u32(&mut payload, net_count);
                for &id in network_ids {
                    put_u64(&mut payload, id);
                }
                let mesh_count = u32::try_from(mesh_ids.len())
                    .map_err(|_| WireError::InvalidField("query_worker_networks_reply.meshes"))?;
                put_u32(&mut payload, mesh_count);
                for &id in mesh_ids {
                    put_u64(&mut payload, id);
                }
                Self::MSG_QUERY_WORKER_NETWORKS_REPLY
            }
            Self::RegisterGroup {
                spec,
                member_job_ids,
                created_unix_ms,
            } => {
                let spec_bytes = spec.encode()?;
                put_u64(&mut payload, *created_unix_ms);
                let spec_len = u16::try_from(spec_bytes.len())
                    .map_err(|_| WireError::InvalidField("register_group.spec"))?;
                put_u16(&mut payload, spec_len);
                payload.extend_from_slice(&spec_bytes);
                let count = u16::try_from(member_job_ids.len())
                    .map_err(|_| WireError::InvalidField("register_group.member_job_ids"))?;
                put_u16(&mut payload, count);
                for job_id in member_job_ids {
                    payload.extend_from_slice(&job_id.to_le_bytes());
                }
                Self::MSG_REGISTER_GROUP
            }
            Self::RegisterGroupReply { error } => {
                put_opt_str(&mut payload, error.as_deref())?;
                Self::MSG_REGISTER_GROUP_REPLY
            }
            Self::GetGroup { group_id } => {
                put_u64(&mut payload, *group_id);
                Self::MSG_GET_GROUP
            }
            Self::GetGroupReply { group } => {
                match group {
                    None => payload.push(0),
                    Some(g) => {
                        payload.push(1);
                        encode_job_group_state(&mut payload, g)?;
                    }
                }
                Self::MSG_GET_GROUP_REPLY
            }
            Self::ListGroups { tenant_id } => {
                match tenant_id {
                    None => payload.push(0),
                    Some(tid) => {
                        payload.push(1);
                        put_u64(&mut payload, *tid);
                    }
                }
                Self::MSG_LIST_GROUPS
            }
            Self::ListGroupsReply { groups } => {
                let count = u32::try_from(groups.len())
                    .map_err(|_| WireError::InvalidField("list_groups_reply.groups"))?;
                put_u32(&mut payload, count);
                for g in groups {
                    encode_job_group_state(&mut payload, g)?;
                    check_frame_cap(&payload)?;
                }
                Self::MSG_LIST_GROUPS_REPLY
            }
            Self::RemoveGroup { group_id } => {
                put_u64(&mut payload, *group_id);
                Self::MSG_REMOVE_GROUP
            }
            Self::RemoveGroupReply { removed, error } => {
                payload.push(u8::from(*removed));
                put_opt_str(&mut payload, error.as_deref())?;
                Self::MSG_REMOVE_GROUP_REPLY
            }
            Self::RecordSnapshotVividView {
                manifest,
                cpu_tag,
                machine_view_digest,
            } => {
                if let Some(tag) = cpu_tag {
                    rvisor_protocol::validate_vivid_cpu_tag(tag)?;
                }
                payload.extend_from_slice(manifest);
                put_opt_str(&mut payload, cpu_tag.as_deref())?;
                payload.extend_from_slice(machine_view_digest);
                Self::MSG_RECORD_SNAPSHOT_VIVID_VIEW
            }
            Self::QuerySnapshotVividView { manifest } => {
                payload.extend_from_slice(manifest);
                Self::MSG_QUERY_SNAPSHOT_VIVID_VIEW
            }
            Self::QuerySnapshotVividViewReply {
                found,
                cpu_tag,
                machine_view_digest,
            } => {
                if let Some(tag) = cpu_tag {
                    rvisor_protocol::validate_vivid_cpu_tag(tag)?;
                }
                payload.push(u8::from(*found));
                put_opt_str(&mut payload, cpu_tag.as_deref())?;
                payload.extend_from_slice(machine_view_digest);
                Self::MSG_QUERY_SNAPSHOT_VIVID_VIEW_REPLY
            }
            Self::Error { message } => {
                put_str(&mut payload, message)?;
                Self::MSG_ERROR
            }
        };

        check_frame_cap(&payload)?;
        let payload_len =
            u32::try_from(payload.len() - ControlFrameHeader::WIRE_LEN).map_err(|_| {
                WireError::FrameTooLarge {
                    len: u32::MAX,
                    max: MAX_CONTROL_FRAME_PAYLOAD,
                }
            })?;
        let header = ControlFrameHeader {
            version: CONTROL_PROTOCOL_VERSION,
            msg_type,
            payload_len,
            correlation_id,
        };
        payload[0..ControlFrameHeader::WIRE_LEN].copy_from_slice(&header.encode());
        Ok(payload)
    }

    /// Decode a complete frame (`ControlFrameHeader` + payload) into `(header, message)`.
    pub fn decode_frame(bytes: &[u8]) -> Result<(ControlFrameHeader, Self), WireError> {
        let header = ControlFrameHeader::decode(bytes)?;
        if header.payload_len > MAX_CONTROL_FRAME_PAYLOAD {
            return Err(WireError::FrameTooLarge {
                len: header.payload_len,
                max: MAX_CONTROL_FRAME_PAYLOAD,
            });
        }
        let expected_total = ControlFrameHeader::WIRE_LEN
            .checked_add(header.payload_len as usize)
            .ok_or(WireError::InvalidField("payload_len"))?;
        if bytes.len() < expected_total {
            return Err(WireError::BufferTooShort {
                expected: expected_total,
                actual: bytes.len(),
            });
        }
        let payload = &bytes[ControlFrameHeader::WIRE_LEN..expected_total];
        let msg = Self::decode_payload(header.msg_type, payload)?;
        Ok((header, msg))
    }

    /// Decode a message body given a parsed [`ControlFrameHeader`]'s `msg_type`.
    pub fn decode_payload(msg_type: u16, payload: &[u8]) -> Result<Self, WireError> {
        let mut cur = Cursor::new(payload);
        let msg = match msg_type {
            Self::MSG_PING => Self::Ping,
            Self::MSG_PONG => Self::Pong {
                shard_id: cur.get_u16()?,
                leader_term: LeaderTerm(cur.get_u64()?),
                log_index: cur.get_u64()?,
            },
            Self::MSG_ACK => Self::Ack,
            Self::MSG_APPEND_CREATE => {
                let leader_term = match cur.get_u8()? {
                    0 => None,
                    1 => Some(LeaderTerm(cur.get_u64()?)),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "append_create.leader_term_present",
                            value: v as u64,
                        });
                    }
                };
                let req_bytes = cur.get_array::<{ JobCreateRequest::WIRE_LEN }>()?;
                let request = JobCreateRequest::decode(&req_bytes)?;
                let now_unix_ms = cur.get_u64()?;
                Self::AppendCreate {
                    leader_term,
                    request,
                    now_unix_ms,
                }
            }
            Self::MSG_APPEND_CREATE_REPLY => {
                let outcome = match cur.get_u8()? {
                    0 => None,
                    1 => Some(CreateOutcome {
                        job_id: JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?),
                        deduplicated: cur.get_bool("append_create_reply.deduplicated")?,
                        log_index: cur.get_u64()?,
                    }),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "append_create_reply.outcome_present",
                            value: v as u64,
                        });
                    }
                };
                let error = cur.get_opt_str(
                    "append_create_reply.error_present",
                    "append_create_reply.error",
                )?;
                Self::AppendCreateReply { outcome, error }
            }
            Self::MSG_APPEND_PLACEMENT => {
                let leader_term = LeaderTerm(cur.get_u64()?);
                let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                let record = PlacementRecord::decode(&p_bytes)?;
                Self::AppendPlacement {
                    leader_term,
                    record,
                }
            }
            Self::MSG_APPEND_PLACEMENT_REPLY => {
                let outcome = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                        let record = PlacementRecord::decode(&p_bytes)?;
                        let next_epoch = PlacementEpoch(cur.get_u64()?);
                        let log_index = cur.get_u64()?;
                        Some(PlacementOutcome {
                            record,
                            next_epoch,
                            log_index,
                        })
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "append_placement_reply.outcome_present",
                            value: v as u64,
                        });
                    }
                };
                let error = cur.get_opt_str(
                    "append_placement_reply.error_present",
                    "append_placement_reply.error",
                )?;
                Self::AppendPlacementReply { outcome, error }
            }
            Self::MSG_APPEND_EXIT => {
                let leader_term = LeaderTerm(cur.get_u64()?);
                let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                let record = ExitRecord::decode(&e_bytes)?;
                let result = cur.get_opt_blob_id("append_exit.result_present")?;
                Self::AppendExit {
                    leader_term,
                    record,
                    result,
                }
            }
            Self::MSG_APPEND_EXIT_REPLY => {
                let outcome = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                        let record = ExitRecord::decode(&e_bytes)?;
                        let exit_count = cur.get_u64()?;
                        let log_index = cur.get_u64()?;
                        Some(ExitOutcome::Recorded {
                            record,
                            exit_count,
                            log_index,
                        })
                    }
                    2 => {
                        let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                        let record = ExitRecord::decode(&e_bytes)?;
                        let exit_count = cur.get_u64()?;
                        Some(ExitOutcome::Deduplicated { record, exit_count })
                    }
                    3 => {
                        let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                        let record = ExitRecord::decode(&e_bytes)?;
                        Some(ExitOutcome::NonTerminalMoved { record })
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "append_exit_reply.outcome_kind",
                            value: v as u64,
                        });
                    }
                };
                let error =
                    cur.get_opt_str("append_exit_reply.error_present", "append_exit_reply.error")?;
                Self::AppendExitReply { outcome, error }
            }
            Self::MSG_POLL_PENDING_CREATES => Self::PollPendingCreates {
                after_log_index: cur.get_u64()?,
                wait_ms: cur.get_u64()?,
            },
            Self::MSG_POLL_PENDING_CREATES_REPLY => {
                let log_index = cur.get_u64()?;
                let leader_term = LeaderTerm(cur.get_u64()?);
                let count = cur.get_u32()? as usize;
                let mut items = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                    let item_log_index = cur.get_u64()?;
                    let req_bytes = cur.get_array::<{ JobCreateRequest::WIRE_LEN }>()?;
                    let request = JobCreateRequest::decode(&req_bytes)?;
                    let next_epoch = PlacementEpoch(cur.get_u64()?);
                    items.push(PendingCreate {
                        job_id,
                        log_index: item_log_index,
                        request,
                        next_epoch,
                    });
                }
                Self::PollPendingCreatesReply {
                    log_index,
                    leader_term,
                    items,
                }
            }
            Self::MSG_REPORT_READY => {
                let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                let attempt = Attempt(cur.get_u32()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let ready = cur.get_bool("report_ready.ready")?;
                let control_endpoint = cur.get_str("report_ready.control_endpoint")?;
                let error_code = i32::from_le_bytes(cur.get_array::<4>()?);
                let error_message = cur.get_str("report_ready.error_message")?;
                Self::ReportReady {
                    job_id,
                    attempt,
                    epoch,
                    ready,
                    control_endpoint,
                    error_code,
                    error_message,
                }
            }
            Self::MSG_WAIT_READY => Self::WaitReady {
                job_id: JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?),
                wait_ms: cur.get_u64()?,
            },
            Self::MSG_WAIT_READY_REPLY => {
                let found = cur.get_bool("wait_ready_reply.found")?;
                let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                let state = JobState::from_u8(cur.get_u8()?)?;
                let placement = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                        Some(PlacementRecord::decode(&p_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "wait_ready_reply.placement_present",
                            value: v as u64,
                        });
                    }
                };
                let ready = cur.get_bool("wait_ready_reply.ready")?;
                let control_endpoint = cur.get_str("wait_ready_reply.control_endpoint")?;
                let failed_code = i32::from_le_bytes(cur.get_array::<4>()?);
                let failed_message = cur.get_str("wait_ready_reply.failed_message")?;
                let exit = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                        Some(ExitRecord::decode(&e_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "wait_ready_reply.exit_present",
                            value: v as u64,
                        });
                    }
                };
                let exit_count = cur.get_u64()?;
                Self::WaitReadyReply {
                    found,
                    job_id,
                    state,
                    placement,
                    ready,
                    control_endpoint,
                    failed_code,
                    failed_message,
                    exit,
                    exit_count,
                }
            }
            Self::MSG_QUERY_JOB => Self::QueryJob {
                job_id: JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?),
            },
            Self::MSG_QUERY_JOB_REPLY => {
                let found = cur.get_bool("query_job_reply.found")?;
                let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                let state = JobState::from_u8(cur.get_u8()?)?;
                let create_request = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let req_bytes = cur.get_array::<{ JobCreateRequest::WIRE_LEN }>()?;
                        Some(JobCreateRequest::decode(&req_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_job_reply.create_request_present",
                            value: v as u64,
                        });
                    }
                };
                let placement = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                        Some(PlacementRecord::decode(&p_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_job_reply.placement_present",
                            value: v as u64,
                        });
                    }
                };
                let ready = cur.get_bool("query_job_reply.ready")?;
                let control_endpoint = cur.get_str("query_job_reply.control_endpoint")?;
                let failed_code = i32::from_le_bytes(cur.get_array::<4>()?);
                let failed_message = cur.get_str("query_job_reply.failed_message")?;
                let exit = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                        Some(ExitRecord::decode(&e_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_job_reply.exit_present",
                            value: v as u64,
                        });
                    }
                };
                let exit_count = cur.get_u64()?;
                let (last_snapshot, last_snapshot_incarnation) = match cur.get_u8()? {
                    0 => (None, 0),
                    1 => (Some(cur.get_array::<32>()?), cur.get_u64()?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_job_reply.last_snapshot_present",
                            value: v as u64,
                        });
                    }
                };
                let incarnation = cur.get_u64()?;
                if last_snapshot.is_some()
                    && (last_snapshot_incarnation == 0 || last_snapshot_incarnation > incarnation)
                {
                    return Err(WireError::InvalidField(
                        "query_job_reply.last_snapshot_incarnation",
                    ));
                }
                let result = cur.get_opt_blob_id("query_job_reply.result_present")?;
                Self::QueryJobReply {
                    found,
                    job_id,
                    state,
                    create_request,
                    placement,
                    ready,
                    control_endpoint,
                    failed_code,
                    failed_message,
                    exit,
                    exit_count,
                    last_snapshot,
                    last_snapshot_incarnation,
                    incarnation,
                    result,
                }
            }
            Self::MSG_LIST_JOBS => Self::ListJobs,
            Self::MSG_LIST_JOBS_REPLY => {
                let count = cur.get_u32()? as usize;
                let mut jobs = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                    let tenant_id = cur.get_u64()?;
                    let runtime = JobRuntime::from_u8(cur.get_u8()?)?;
                    let tier = decode_job_tier(cur.get_u8()?)?;
                    let preemption_outcome = decode_preemption_outcome(cur.get_u8()?)?;
                    let cpu_millis = cur.get_u32()?;
                    let memory_mib = cur.get_u32()?;
                    let state = JobState::from_u8(cur.get_u8()?)?;
                    let worker_id = cur.get_u64()?;
                    let attempt = Attempt(cur.get_u32()?);
                    let epoch = PlacementEpoch(cur.get_u64()?);
                    let control_endpoint = cur.get_str("job_summary.control_endpoint")?;
                    let exit_code = match cur.get_u8()? {
                        0 => None,
                        1 => Some(i32::from_le_bytes(cur.get_array::<4>()?)),
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "job_summary.exit_code_present",
                                value: v as u64,
                            });
                        }
                    };
                    let exit_reason = match cur.get_u8()? {
                        0 => None,
                        1 => Some(decode_exit_reason(cur.get_u8()?)?),
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "job_summary.exit_reason_present",
                                value: v as u64,
                            });
                        }
                    };
                    jobs.push(JobSummary {
                        job_id,
                        tenant_id,
                        runtime,
                        tier,
                        preemption_outcome,
                        cpu_millis,
                        memory_mib,
                        state,
                        worker_id,
                        attempt,
                        epoch,
                        control_endpoint,
                        exit_code,
                        exit_reason,
                    });
                }
                Self::ListJobsReply { jobs }
            }
            Self::MSG_REGISTER_WORKER => Self::RegisterWorker {
                worker: decode_worker_summary(&mut cur)?,
            },
            Self::MSG_UNREGISTER_WORKER => Self::UnregisterWorker {
                worker_id: cur.get_u64()?,
            },
            Self::MSG_LIST_WORKERS => Self::ListWorkers,
            Self::MSG_LIST_WORKERS_REPLY => {
                let count = cur.get_u32()? as usize;
                let mut workers = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    workers.push(decode_worker_summary(&mut cur)?);
                }
                Self::ListWorkersReply { workers }
            }
            Self::MSG_LIVE_JOB_ROOTS => Self::LiveJobRoots,
            Self::MSG_LIVE_JOB_ROOTS_REPLY => {
                let count = cur.get_u32()? as usize;
                let mut roots = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                    let manifest_blob =
                        cur.get_opt_blob_id("live_job_root.manifest_blob_present")?;
                    let spec_blob = cur.get_opt_blob_id("live_job_root.spec_blob_present")?;
                    let result_blob = cur.get_opt_blob_id("live_job_root.result_blob_present")?;
                    roots.push(LiveJobRoot {
                        job_id,
                        manifest_blob,
                        spec_blob,
                        result_blob,
                    });
                }
                Self::LiveJobRootsReply { roots }
            }
            Self::MSG_RECORD_MANIFEST_OWNER => Self::RecordManifestOwner {
                job_id: JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?),
                manifest: cur.get_array::<32>()?,
                capture_incarnation: cur.get_u64()?,
            },
            Self::MSG_RECORD_MANIFEST_OWNER_REPLY => Self::RecordManifestOwnerReply {
                error: cur.get_opt_str(
                    "record_manifest_owner_reply.error_present",
                    "record_manifest_owner_reply.error",
                )?,
            },
            Self::MSG_MANIFEST_OWNED => Self::ManifestOwned {
                tenant_id: cur.get_u64()?,
                manifest: cur.get_array::<32>()?,
            },
            Self::MSG_MANIFEST_OWNED_REPLY => Self::ManifestOwnedReply {
                owned: cur.get_bool("manifest_owned_reply.owned")?,
            },
            Self::MSG_GET_SHARD_CAPABILITIES => Self::GetShardCapabilities,
            Self::MSG_SHARD_CAPABILITIES_REPLY => Self::ShardCapabilitiesReply {
                supported_version: cur.get_u16()?,
                effective_version: cur.get_u16()?,
            },
            Self::MSG_REMOVE_MANIFEST_OWNER => Self::RemoveManifestOwner {
                tenant_id: cur.get_u64()?,
                manifest: cur.get_array::<32>()?,
            },
            Self::MSG_REMOVE_MANIFEST_OWNER_REPLY => Self::RemoveManifestOwnerReply {
                removed: cur.get_bool("remove_manifest_owner_reply.removed")?,
                error: cur.get_opt_str(
                    "remove_manifest_owner_reply.error_present",
                    "remove_manifest_owner_reply.error",
                )?,
            },
            Self::MSG_QUERY_JOB_LOCATION => Self::QueryJobLocation {
                job_id: JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?),
            },
            Self::MSG_QUERY_JOB_LOCATION_REPLY => {
                let shard_id = cur.get_u16()?;
                let found = cur.get_bool("query_job_location_reply.found")?;
                let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
                let incarnation = cur.get_u64()?;
                let create_request = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let req_bytes = cur.get_array::<{ JobCreateRequest::WIRE_LEN }>()?;
                        Some(JobCreateRequest::decode(&req_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_job_location_reply.create_request_present",
                            value: v as u64,
                        });
                    }
                };
                let placement = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                        Some(PlacementRecord::decode(&p_bytes)?)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_job_location_reply.placement_present",
                            value: v as u64,
                        });
                    }
                };
                let worker = match cur.get_u8()? {
                    0 => None,
                    1 => Some(decode_worker_summary(&mut cur)?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_job_location_reply.worker_present",
                            value: v as u64,
                        });
                    }
                };
                if !found
                    && (incarnation != 0
                        || create_request.is_some()
                        || placement.is_some()
                        || worker.is_some())
                {
                    return Err(WireError::InvalidField("query_job_location_reply.found"));
                }
                if found && create_request.is_none() {
                    return Err(WireError::InvalidField(
                        "query_job_location_reply.create_request",
                    ));
                }
                if placement.is_none() && worker.is_some() {
                    return Err(WireError::InvalidField("query_job_location_reply.worker"));
                }
                if let (Some(p), Some(w)) = (&placement, &worker)
                    && w.worker_id != p.worker_id
                {
                    return Err(WireError::InvalidField(
                        "query_job_location_reply.worker_id",
                    ));
                }
                Self::QueryJobLocationReply {
                    shard_id,
                    found,
                    job_id,
                    incarnation,
                    create_request,
                    placement,
                    worker,
                }
            }
            Self::MSG_RECORD_JOB_GPU_CLASS => Self::RecordJobGpuClass {
                job_id: JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?),
                gpu_class: decode_gpu_class(&mut cur)?,
            },
            Self::MSG_RECORD_SNAPSHOT_GPU_CLASS => Self::RecordSnapshotGpuClass {
                manifest: cur.get_array::<32>()?,
                gpu_class: decode_gpu_class(&mut cur)?,
            },
            Self::MSG_QUERY_SNAPSHOT_GPU_CLASS => Self::QuerySnapshotGpuClass {
                manifest: cur.get_array::<32>()?,
            },
            Self::MSG_QUERY_SNAPSHOT_GPU_CLASS_REPLY => {
                let gpu_class = match cur.get_u8()? {
                    0 => None,
                    1 => Some(decode_gpu_class(&mut cur)?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "query_snapshot_gpu_class_reply.present",
                            value: v as u64,
                        });
                    }
                };
                Self::QuerySnapshotGpuClassReply { gpu_class }
            }
            Self::MSG_QUERY_WORKER_NETWORKS => Self::QueryWorkerNetworks {
                worker_identity: cur.get_str("query_worker_networks.worker_identity")?,
            },
            Self::MSG_QUERY_WORKER_NETWORKS_REPLY => {
                let net_count = cur.get_u32()? as usize;
                let max_u64s = cur.remaining() / 8;
                if net_count > max_u64s {
                    return Err(WireError::BufferTooShort {
                        expected: net_count.saturating_mul(8),
                        actual: cur.remaining(),
                    });
                }
                let mut network_ids = Vec::with_capacity(net_count);
                for _ in 0..net_count {
                    network_ids.push(cur.get_u64()?);
                }
                let mesh_count = cur.get_u32()? as usize;
                if mesh_count > cur.remaining() / 8 {
                    return Err(WireError::BufferTooShort {
                        expected: mesh_count.saturating_mul(8),
                        actual: cur.remaining(),
                    });
                }
                let mut mesh_ids = Vec::with_capacity(mesh_count);
                for _ in 0..mesh_count {
                    mesh_ids.push(cur.get_u64()?);
                }
                Self::QueryWorkerNetworksReply {
                    network_ids,
                    mesh_ids,
                }
            }
            Self::MSG_REGISTER_GROUP => {
                let created_unix_ms = cur.get_u64()?;
                let spec_len = usize::from(cur.get_u16()?);
                let spec = JobGroupSpec::decode(cur.get_slice(spec_len)?)?;
                let count = usize::from(cur.get_u16()?);
                let mut member_job_ids = Vec::with_capacity(count.min(256));
                for _ in 0..count {
                    member_job_ids.push(JobId::from_le_bytes(cur.get_array::<10>()?));
                }
                Self::RegisterGroup {
                    spec,
                    member_job_ids,
                    created_unix_ms,
                }
            }
            Self::MSG_REGISTER_GROUP_REPLY => Self::RegisterGroupReply {
                error: cur.get_opt_str(
                    "register_group_reply.has_error",
                    "register_group_reply.error",
                )?,
            },
            Self::MSG_GET_GROUP => Self::GetGroup {
                group_id: cur.get_u64()?,
            },
            Self::MSG_GET_GROUP_REPLY => {
                let group = match cur.get_u8()? {
                    0 => None,
                    1 => Some(decode_job_group_state(&mut cur)?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "get_group_reply.present",
                            value: u64::from(v),
                        });
                    }
                };
                Self::GetGroupReply { group }
            }
            Self::MSG_LIST_GROUPS => {
                let tenant_id = match cur.get_u8()? {
                    0 => None,
                    1 => Some(cur.get_u64()?),
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "list_groups.has_tenant_id",
                            value: u64::from(v),
                        });
                    }
                };
                Self::ListGroups { tenant_id }
            }
            Self::MSG_LIST_GROUPS_REPLY => {
                let count = cur.get_u32()? as usize;
                let mut groups = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    groups.push(decode_job_group_state(&mut cur)?);
                }
                Self::ListGroupsReply { groups }
            }
            Self::MSG_REMOVE_GROUP => Self::RemoveGroup {
                group_id: cur.get_u64()?,
            },
            Self::MSG_REMOVE_GROUP_REPLY => Self::RemoveGroupReply {
                removed: cur.get_bool("remove_group_reply.removed")?,
                error: cur
                    .get_opt_str("remove_group_reply.has_error", "remove_group_reply.error")?,
            },
            Self::MSG_RECORD_SNAPSHOT_VIVID_VIEW => {
                let manifest = cur.get_array::<32>()?;
                let cpu_tag = cur.get_opt_str(
                    "record_snapshot_vivid_view.has_cpu_tag",
                    "record_snapshot_vivid_view.cpu_tag",
                )?;
                if let Some(ref tag) = cpu_tag {
                    rvisor_protocol::validate_vivid_cpu_tag(tag)?;
                }
                let machine_view_digest = cur.get_array::<32>()?;
                Self::RecordSnapshotVividView {
                    manifest,
                    cpu_tag,
                    machine_view_digest,
                }
            }
            Self::MSG_QUERY_SNAPSHOT_VIVID_VIEW => Self::QuerySnapshotVividView {
                manifest: cur.get_array::<32>()?,
            },
            Self::MSG_QUERY_SNAPSHOT_VIVID_VIEW_REPLY => {
                let found = cur.get_bool("query_snapshot_vivid_view_reply.found")?;
                let cpu_tag = cur.get_opt_str(
                    "query_snapshot_vivid_view_reply.has_cpu_tag",
                    "query_snapshot_vivid_view_reply.cpu_tag",
                )?;
                if let Some(ref tag) = cpu_tag {
                    rvisor_protocol::validate_vivid_cpu_tag(tag)?;
                }
                let machine_view_digest = cur.get_array::<32>()?;
                Self::QuerySnapshotVividViewReply {
                    found,
                    cpu_tag,
                    machine_view_digest,
                }
            }
            Self::MSG_ERROR => Self::Error {
                message: cur.get_str("error.message")?,
            },
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "control_frame_header.msg_type",
                    value: v as u64,
                });
            }
        };

        if cur.remaining() != 0 {
            return Err(WireError::TrailingBytes(cur.remaining()));
        }
        Ok(msg)
    }
}

/// Encode and write one framed [`ControlMessage`] to `writer`, then flush.
pub fn write_control_frame<W: Write>(
    writer: &mut W,
    correlation_id: u64,
    msg: &ControlMessage,
) -> Result<(), RpcError> {
    let bytes = msg.encode_frame(correlation_id)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Read one complete framed [`ControlMessage`] from `reader`.
pub fn read_control_frame<R: Read>(
    reader: &mut R,
) -> Result<(ControlFrameHeader, ControlMessage), RpcError> {
    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic)?;
    read_frame_after_magic(reader, magic)
}

/// Read the remainder of a framed [`ControlMessage`] after the leading 4 magic bytes
/// have already been read (for multiplexing `"RVSC"` alongside `"RVSP"` on one socket).
pub fn read_frame_after_magic<R: Read>(
    reader: &mut R,
    magic: [u8; 4],
) -> Result<(ControlFrameHeader, ControlMessage), RpcError> {
    if magic != CONTROL_FRAME_MAGIC {
        return Err(RpcError::Wire(WireError::InvalidMagic(magic)));
    }
    let mut rest = [0u8; 16];
    reader.read_exact(&mut rest)?;
    let header = ControlFrameHeader::decode_after_magic(magic, &rest)?;
    if header.payload_len > MAX_CONTROL_FRAME_PAYLOAD {
        return Err(RpcError::FrameTooLarge {
            len: header.payload_len,
            max: MAX_CONTROL_FRAME_PAYLOAD,
        });
    }
    let expected_len = header.payload_len as usize;
    let mut payload = Vec::with_capacity(expected_len.min(64 * 1024));
    if expected_len > 0 {
        let mut limited = reader.take(u64::from(header.payload_len));
        limited.read_to_end(&mut payload)?;
        if payload.len() != expected_len {
            return Err(RpcError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated control RPC frame payload",
            )));
        }
    }
    let msg = ControlMessage::decode_payload(header.msg_type, &payload)?;
    Ok((header, msg))
}

fn encode_worker_summary(payload: &mut Vec<u8>, w: &WorkerSummary) -> Result<(), WireError> {
    put_u64(payload, w.worker_id);
    put_str(payload, &w.identity)?;
    put_str(payload, &w.spiffe_uri)?;
    put_str(payload, &w.listen_addr)?;
    put_str(payload, &w.tunnel_addr)?;
    payload.push(w.arch as u8);
    put_u64(payload, w.lease_term.0);
    put_u32(payload, w.total_cpu_millis);
    put_u32(payload, w.free_cpu_millis);
    put_u32(payload, w.total_memory_mib);
    put_u32(payload, w.free_memory_mib);
    payload.push(u8::from(w.reclaimable));
    payload.push(u8::from(w.draining));
    put_u32(payload, w.active_jobs);
    Ok(())
}

fn decode_worker_summary(cur: &mut Cursor<'_>) -> Result<WorkerSummary, WireError> {
    let worker_id = cur.get_u64()?;
    let identity = cur.get_str("worker_summary.identity")?;
    let spiffe_uri = cur.get_str("worker_summary.spiffe_uri")?;
    let listen_addr = cur.get_str("worker_summary.listen_addr")?;
    let tunnel_addr = cur.get_str("worker_summary.tunnel_addr")?;
    let arch = match cur.get_u8()? {
        1 => HostArch::Arm64,
        2 => HostArch::X86_64,
        v => {
            return Err(WireError::InvalidDiscriminant {
                field: "worker_summary.arch",
                value: v as u64,
            });
        }
    };
    let lease_term = LeaseTerm(cur.get_u64()?);
    let total_cpu_millis = cur.get_u32()?;
    let free_cpu_millis = cur.get_u32()?;
    let total_memory_mib = cur.get_u32()?;
    let free_memory_mib = cur.get_u32()?;
    let reclaimable = cur.get_bool("worker_summary.reclaimable")?;
    let draining = cur.get_bool("worker_summary.draining")?;
    let active_jobs = cur.get_u32()?;
    Ok(WorkerSummary {
        worker_id,
        identity,
        spiffe_uri,
        listen_addr,
        tunnel_addr,
        arch,
        lease_term,
        total_cpu_millis,
        free_cpu_millis,
        total_memory_mib,
        free_memory_mib,
        reclaimable,
        draining,
        active_jobs,
    })
}

fn encode_job_group_state(payload: &mut Vec<u8>, g: &JobGroupState) -> Result<(), WireError> {
    let spec_bytes = g.spec.encode()?;
    let spec_len = u16::try_from(spec_bytes.len())
        .map_err(|_| WireError::InvalidField("job_group_state.spec"))?;
    put_u64(payload, g.created_unix_ms);
    put_u64(payload, g.updated_unix_ms);
    put_u16(payload, spec_len);
    payload.extend_from_slice(&spec_bytes);
    let count = u16::try_from(g.members.len())
        .map_err(|_| WireError::InvalidField("job_group_state.members"))?;
    put_u16(payload, count);
    for m in &g.members {
        payload.extend_from_slice(&m.job_id.to_le_bytes());
        put_u16(payload, m.rank);
        payload.push(m.state as u8);
    }
    Ok(())
}

fn decode_job_group_state(cur: &mut Cursor<'_>) -> Result<JobGroupState, WireError> {
    let created_unix_ms = cur.get_u64()?;
    let updated_unix_ms = cur.get_u64()?;
    let spec_len = usize::from(cur.get_u16()?);
    let spec = JobGroupSpec::decode(cur.get_slice(spec_len)?)?;
    let count = usize::from(cur.get_u16()?);
    let mut member_job_ids = Vec::with_capacity(count.min(256));
    let mut members = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
        let rank = cur.get_u16()?;
        let state = JobState::from_u8(cur.get_u8()?)?;
        member_job_ids.push(job_id);
        members.push(JobGroupMemberStatus {
            job_id,
            rank,
            state,
        });
    }
    Ok(JobGroupState {
        spec,
        member_job_ids,
        members,
        created_unix_ms,
        updated_unix_ms,
    })
}

fn decode_job_tier(v: u8) -> Result<JobTier, WireError> {
    match v {
        0 => Ok(JobTier::OnDemand),
        1 => Ok(JobTier::Spot),
        2 => Ok(JobTier::Batch),
        _ => Err(WireError::InvalidDiscriminant {
            field: "job_summary.tier",
            value: v as u64,
        }),
    }
}

fn decode_preemption_outcome(v: u8) -> Result<PreemptionOutcome, WireError> {
    match v {
        0 => Ok(PreemptionOutcome::Move),
        1 => Ok(PreemptionOutcome::Stop),
        2 => Ok(PreemptionOutcome::Terminate),
        _ => Err(WireError::InvalidDiscriminant {
            field: "job_summary.preemption_outcome",
            value: v as u64,
        }),
    }
}

fn decode_exit_reason(v: u8) -> Result<ExitReason, WireError> {
    match v {
        0 => Ok(ExitReason::Exited),
        1 => Ok(ExitReason::Signaled),
        2 => Ok(ExitReason::Moved),
        3 => Ok(ExitReason::Killed),
        4 => Ok(ExitReason::Failed),
        other => Err(WireError::InvalidDiscriminant {
            field: "job_summary.exit_reason",
            value: other as u64,
        }),
    }
}

fn encode_gpu_class(out: &mut Vec<u8>, gc: &GpuClass) -> Result<(), WireError> {
    put_u16(out, gc.pci_vendor_id);
    put_u16(out, gc.pci_device_id);
    put_u32(out, gc.memory_mib);
    put_str(out, &gc.driver_version)?;
    put_str(out, &gc.mig_profile)?;
    Ok(())
}

fn decode_gpu_class(cur: &mut Cursor<'_>) -> Result<GpuClass, WireError> {
    Ok(GpuClass {
        pci_vendor_id: cur.get_u16()?,
        pci_device_id: cur.get_u16()?,
        memory_mib: cur.get_u32()?,
        driver_version: cur.get_str("gpu_class.driver_version")?,
        mig_profile: cur.get_str("gpu_class.mig_profile")?,
    })
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) -> Result<(), WireError> {
    let len = u16::try_from(s.len()).map_err(|_| WireError::InvalidField("string_len"))?;
    put_u16(out, len);
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn put_opt_str(out: &mut Vec<u8>, s: Option<&str>) -> Result<(), WireError> {
    match s {
        None => {
            out.push(0);
            Ok(())
        }
        Some(v) => {
            out.push(1);
            put_str(out, v)
        }
    }
}

fn put_opt_blob_id(out: &mut Vec<u8>, blob: Option<BlobId>) {
    match blob {
        None => out.push(0),
        Some(b) => {
            out.push(1);
            out.extend_from_slice(&b.to_bytes());
        }
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn get_slice(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(len).ok_or(WireError::BufferTooShort {
            expected: usize::MAX,
            actual: self.buf.len(),
        })?;
        if end > self.buf.len() {
            return Err(WireError::BufferTooShort {
                expected: end,
                actual: self.buf.len(),
            });
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn get_array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let s = self.get_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    fn get_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.get_array::<1>()?[0])
    }

    fn get_bool(&mut self, field: &'static str) -> Result<bool, WireError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(WireError::InvalidDiscriminant {
                field,
                value: v as u64,
            }),
        }
    }

    fn get_u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    fn get_u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }

    fn get_str(&mut self, field: &'static str) -> Result<String, WireError> {
        let len = self.get_u16()? as usize;
        let bytes = self.get_slice(len)?;
        std::str::from_utf8(bytes)
            .map(ToOwned::to_owned)
            .map_err(|_| WireError::InvalidField(field))
    }

    fn get_opt_str(
        &mut self,
        present_field: &'static str,
        value_field: &'static str,
    ) -> Result<Option<String>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_str(value_field)?)),
            v => Err(WireError::InvalidDiscriminant {
                field: present_field,
                value: v as u64,
            }),
        }
    }

    fn get_opt_blob_id(
        &mut self,
        present_field: &'static str,
    ) -> Result<Option<BlobId>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => {
                let bytes = self.get_array::<{ BlobId::WIRE_LEN }>()?;
                let blob = BlobId::from_bytes(bytes);
                if !blob.is_zero() {
                    blob.tag.algorithm()?;
                }
                Ok(Some(blob))
            }
            v => Err(WireError::InvalidDiscriminant {
                field: present_field,
                value: v as u64,
            }),
        }
    }
}
