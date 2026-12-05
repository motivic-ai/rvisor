//! Fixed-layout, versioned worker API messages (`join`, `spawn` with its two
//! per-item answers, `cancel`, `terminate`, `drain`, and `exit` reporting).

use crate::exec::MAX_EXEC_OUTPUT_BYTES;
use crate::ids::{
    Attempt, BlobId, Digest, JobId, LeaderTerm, LeaseTerm, PlacementEpoch, ProjectId, RequestId,
    ShardId, WorkerId,
};
use crate::peer_auth::{PEER_AUTH_LEN, PeerAuth};
use crate::records::{ExitRecord, JobRuntime, MAX_MESH_MEMBERSHIPS, validate_mesh_ids};
use crate::runtime::RuntimeMaintenanceNotice;
use crate::runtime_exec_handle::{
    MAX_EXEC_ERROR_LEN, RuntimeExecOutputSlice, RuntimeExecStart, RuntimeExecStatus,
    RuntimeExecStreamEvent,
};
use crate::runtime_fs::{
    MAX_FS_CHUNK_BYTES, RuntimeFsRequest, RuntimeFsResponse, RuntimeFsWatchEvent,
};
use crate::{
    FRAME_MAGIC, MAX_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION, WireError, is_supported_version,
};

/// Fixed 20-byte frame header preceding every binary protocol message.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl FrameHeader {
    pub const WIRE_LEN: usize = 20;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    /// Decode a frame header at [`PROTOCOL_VERSION`].
    ///
    /// Both the worker and warden channels share this single header layout; any
    /// version other than [`PROTOCOL_VERSION`] is refused with
    /// [`WireError::UnsupportedVersion`] before inspecting the payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().unwrap();
        if magic != FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        if !is_supported_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let msg_type = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
        let payload_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if payload_len > MAX_FRAME_PAYLOAD_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_FRAME_PAYLOAD_LEN,
            });
        }
        Ok(Self {
            version,
            msg_type,
            payload_len,
            correlation_id: u64::from_le_bytes(bytes[12..20].try_into().unwrap()),
        })
    }
}

/// Host CPU architecture reported during worker `join`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum HostArch {
    Arm64 = 1,
    X86_64 = 2,
}

/// Most GPU slot classes one host may report in [`HostProbe::gpu_classes`].
pub const MAX_GPU_SLOT_CLASSES: usize = 64;

/// Longest `model`, `driver_version` or `mig_profile` of a [`GpuSlotClass`], in bytes.
pub const MAX_GPU_CLASS_STRING_LEN: usize = 128;

/// What a GPU restore has to match exactly; a new job matches all of it but `driver_version`.
/// Nothing in it identifies a host.
///
/// Wire rule: classes compare by `pci_vendor_id`, then `pci_device_id`, `memory_mib`,
/// `driver_version`, `mig_profile`, strings by their bytes. `Ord` is derived, so the fields
/// must stay declared in that order.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct GpuClass {
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
    /// Memory of one slot in MiB.
    pub memory_mib: u32,
    /// Host driver version, e.g. `580.105.08`.
    pub driver_version: String,
    /// MIG profile (e.g. `1g.10gb`) when a slot is a slice of a card; empty for a whole card.
    pub mig_profile: String,
}

/// The slots of one [`GpuClass`] a host offers: whole cards, or MIG slices of one profile.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct GpuSlotClass {
    pub class: GpuClass,
    /// Card model as the driver names it, e.g. `NVIDIA H100 80GB HBM3`. For display only: it
    /// is not part of the class, and two hosts may spell it differently for one class.
    pub model: String,
    pub count: u16,
}

/// The one byte of a [`HostProbe`] that says what the host can run, as a set of bits.
///
/// The byte held `has_kvm` alone as `0` or `1`, so a probe written before the other bits
/// existed reads as it did, here and where membership stores it.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HostCapabilities {
    pub has_kvm: bool,
    pub vivid: bool,
    pub vivid_partial_restore: bool,
}

impl HostCapabilities {
    const KVM: u8 = 1;
    const VIVID: u8 = 1 << 1;
    const VIVID_PARTIAL_RESTORE: u8 = 1 << 2;
    const FIELD: &'static str = "host_probe.capabilities";

    pub const fn to_byte(self) -> u8 {
        (if self.has_kvm { Self::KVM } else { 0 })
            | (if self.vivid { Self::VIVID } else { 0 })
            | (if self.vivid_partial_restore {
                Self::VIVID_PARTIAL_RESTORE
            } else {
                0
            })
    }

    /// Refuses a bit this build does not know, `vivid` without `has_kvm`, and
    /// `vivid_partial_restore` without `vivid`.
    pub const fn from_byte(byte: u8) -> Result<Self, WireError> {
        let caps = Self {
            has_kvm: byte & Self::KVM != 0,
            vivid: byte & Self::VIVID != 0,
            vivid_partial_restore: byte & Self::VIVID_PARTIAL_RESTORE != 0,
        };
        if byte & !(Self::KVM | Self::VIVID | Self::VIVID_PARTIAL_RESTORE) != 0 {
            return Err(WireError::InvalidDiscriminant {
                field: Self::FIELD,
                value: byte as u64,
            });
        }
        match caps.validate() {
            Ok(()) => Ok(caps),
            Err(err) => Err(err),
        }
    }

    pub const fn validate(self) -> Result<(), WireError> {
        if (self.vivid && !self.has_kvm) || (self.vivid_partial_restore && !self.vivid) {
            return Err(WireError::InvalidField(Self::FIELD));
        }
        Ok(())
    }
}

/// Maximum number of curated Vivid CPU generation tags advertised per worker (`#2156`).
pub const MAX_VIVID_CPU_TAGS: usize = 16;

/// Maximum byte length of a single Vivid CPU generation tag (`#2156`).
pub const MAX_VIVID_CPU_TAG_LEN: usize = 64;

/// Maximum number of runtime metric points returned in one [`WorkerJobSeriesResponse`] (`#1543`).
pub const MAX_JOB_SERIES_POINTS: usize = 720;

/// Validate a single Vivid CPU generation tag (`1..=64` ASCII `[a-z0-9._-]`).
pub fn validate_vivid_cpu_tag(tag: &str) -> Result<(), WireError> {
    if tag.is_empty()
        || tag.len() > MAX_VIVID_CPU_TAG_LEN
        || !tag.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
    {
        return Err(WireError::InvalidField("vivid.cpu_tag"));
    }
    Ok(())
}

/// Validate a bounded list of unique Vivid CPU generation tags.
pub fn validate_vivid_cpu_tags(tags: &[String]) -> Result<(), WireError> {
    if tags.len() > MAX_VIVID_CPU_TAGS {
        return Err(WireError::InvalidField("host_probe.vivid_cpu_tags"));
    }
    for (idx, tag) in tags.iter().enumerate() {
        validate_vivid_cpu_tag(tag)?;
        if tags[..idx].iter().any(|prev| prev == tag) {
            return Err(WireError::InvalidField("host_probe.vivid_cpu_tags"));
        }
    }
    Ok(())
}

/// Host capability probe sent on `join` in one round trip.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostProbe {
    pub arch: HostArch,
    pub cpu_feature_fingerprint: Digest,
    pub total_memory_mib: u32,
    pub total_cpu_millis: u32,
    pub has_kvm: bool,
    /// The worker runs [`crate::JobRuntime::Vivid`] jobs: it has a monitor binary and the
    /// monitor's own probe passed. Requires `has_kvm`.
    pub vivid: bool,
    /// The worker's monitor can restore a snapshot that is not fully resident. Requires `vivid`.
    pub vivid_partial_restore: bool,
    pub reclaimable: bool,
    pub reclaim_notice_ms: u32,
    /// Physical GPUs on the host. Carried by every protocol version.
    pub gpu_count: u16,
    pub kernel_major: u16,
    pub kernel_minor: u16,
    /// Host page size in bytes (only 4096-byte hosts are eligible for placement).
    pub page_size_bytes: u32,
    /// Guest-usable virtual address width in bits (48 on arm64, 47 on x86-64).
    pub user_va_bits: u8,
    pub warden_build_digest: Digest,
    /// Host GPU interconnect/NUMA/NVLink topology summary advertised at join (`#2901`).
    pub gpu_topology: crate::GpuTopologySummary,
    /// Assignable GPU slots by class: strictly ascending by [`GpuClass`], no zero `count`, at
    /// most [`MAX_GPU_SLOT_CLASSES`]. Always encoded and checked on `JoinRequest`.
    pub gpu_classes: Vec<GpuSlotClass>,
    /// SHA-256 digest of the host's native Vivid KVM machine view (`view=<64-hex>` from
    /// `rvisor-vivid-monitor --probe`; all-zero when Vivid is unavailable or unreported).
    pub vivid_machine_view_digest: Digest,
    /// Curated Vivid CPU generation tags supported by this host (`cpu_tags=<csv>` from
    /// `rvisor-vivid-monitor --probe`, `#2156`). Empty when Vivid is unavailable or none apply.
    pub vivid_cpu_tags: Vec<String>,
}

impl HostProbe {
    pub const fn capabilities(&self) -> HostCapabilities {
        HostCapabilities {
            has_kvm: self.has_kvm,
            vivid: self.vivid,
            vivid_partial_restore: self.vivid_partial_restore,
        }
    }
}

/// Worker join request (control plane answers in one round trip with [`JoinResponse`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JoinRequest {
    pub min_protocol_version: u16,
    pub max_protocol_version: u16,
    pub identity: String,
    pub listen_addr: String,
    /// UDP address (`ip:port`) other workers' switches send tunnelled sandbox traffic to,
    /// or empty if this worker has no tunnel. Stored by membership and the scheduler and
    /// read by the API and peer-directory consumers.
    pub tunnel_addr: String,
    pub probe: HostProbe,
}

/// Control-plane answer to [`JoinRequest`] in one round trip.
///
/// Leases are monotonic durations, never wall-clock timestamps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JoinResponse {
    pub negotiated_protocol_version: u16,
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    pub lease_duration_ms: u64,
    pub fence_margin_ms: u64,
    pub tunnel_key: [u8; 32],
    pub telemetry_interval_ms: u32,
}

/// Restore or clone mode for a `spawn` item.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SpawnMode {
    Resume = 0,
    Clone = 1,
}

/// Source image or snapshot for a `spawn` item.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SpawnSource {
    /// Restore or clone from a snapshot manifest index blob, plus an optional spec index blob
    /// (`BlobId::ZERO` when none).
    Manifest { manifest: BlobId, spec: BlobId },
    /// Cold-boot from a spec index blob (the spec itself names the image blob; used in G1 and template builds).
    ColdBoot { spec: BlobId },
    /// Run a [`crate::JobRuntime::Bare`] job: the spec index blob is a cold-boot spec whose image
    /// is a data blob holding the executable, started directly by the worker with no warden.
    Bare { spec: BlobId },
    /// Run a [`crate::JobKind::ImageBuild`] job: the spec index blob is an `ImageBuildSpec`
    /// (`RVBS`), executed by the worker's build runner with no sandbox.
    ImageBuild { spec: BlobId },
}

/// Resource limits for a spawned job.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct JobLimits {
    pub cpu_millis: u32,
    pub memory_mib: u32,
}

/// Maximum byte length of [`SpawnItem::sealed_secrets`] (64 KiB).
pub const MAX_SEALED_SECRETS_BYTES: usize = 64 * 1024;

/// Single job launch item inside a [`SpawnBatch`].
///
/// [`std::fmt::Debug`] always redacts [`Self::sealed_secrets`] to its byte length.
#[derive(Clone, Eq, PartialEq)]
pub struct SpawnItem {
    /// Number of GPU slots to give this job, from its create record.
    pub gpu_count: u16,
    /// Model selector each assigned slot must match, from the create record.
    pub gpu_kind: crate::GpuKind,
    pub request_id: RequestId,
    pub job_id: JobId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub source: SpawnSource,
    pub mode: SpawnMode,
    /// What isolates the job (`JobCreateRequest::runtime`). The source says where the job starts
    /// from and this says what runs it: [`SpawnSource::Bare`] goes with [`JobRuntime::Bare`] and
    /// with no other, and a worker refuses an item where the two disagree
    /// ([`RefusalReason::InvalidSpec`]) or whose runtime it does not run
    /// ([`RefusalReason::UnsupportedBuild`]).
    pub runtime: JobRuntime,
    pub limits: JobLimits,
    pub deadline_unix_ms: u64,
    /// Tenant that owns the job (`JobCreateRequest::tenant_id`), so the worker can
    /// place the sandbox on its tenant's network without trusting the spec (`0` is
    /// also the operator tenant of bare jobs).
    pub tenant_id: ProjectId,
    /// Environment inside the project (`JobCreateRequest::environment_id`); `0` is the
    /// project's default environment.
    pub environment_id: u32,
    /// Mesh memberships (`JobCreateRequest::mesh_ids`) in canonical form.
    pub mesh_ids: [u64; MAX_MESH_MEMBERSHIPS],
    /// Option B AEAD-sealed spawn secrets bundle bound to `(job_id, tenant_id, attempt, epoch)`.
    /// Empty when the job carries no secrets (zero-tax path). Bounded to [`MAX_SEALED_SECRETS_BYTES`].
    pub sealed_secrets: Vec<u8>,
    /// Optional curated Vivid CPU generation tag (`--cpu-tag <tag>`) for [`JobRuntime::Vivid`]
    /// boots and snapshot restores (`#2156`). Must be `None` for non-Vivid runtimes.
    pub vivid_cpu_tag: Option<String>,
}

impl core::fmt::Debug for SpawnItem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SpawnItem")
            .field("gpu_count", &self.gpu_count)
            .field("gpu_kind", &self.gpu_kind)
            .field("request_id", &self.request_id)
            .field("job_id", &self.job_id)
            .field("attempt", &self.attempt)
            .field("epoch", &self.epoch)
            .field("source", &self.source)
            .field("mode", &self.mode)
            .field("runtime", &self.runtime)
            .field("limits", &self.limits)
            .field("deadline_unix_ms", &self.deadline_unix_ms)
            .field("tenant_id", &self.tenant_id)
            .field("environment_id", &self.environment_id)
            .field("mesh_ids", &self.mesh_ids)
            .field("sealed_secrets_len", &self.sealed_secrets.len())
            .field("vivid_cpu_tag", &self.vivid_cpu_tag)
            .finish()
    }
}

/// Batched spawn push from a shard leader to a worker.
///
/// Carries both `leader_term` and `lease_term`; the worker refuses any batch
/// stale in either counter. Each item produces two independent answers without
/// waiting for the rest of the batch: [`SpawnAdmitReply`] and [`SpawnReadyEvent`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpawnBatch {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub items: Vec<SpawnItem>,
}

/// Reason a worker refused a [`SpawnItem`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum RefusalReason {
    StaleLeaderTerm = 1,
    StaleLeaseTerm = 2,
    Tombstoned = 3,
    Draining = 4,
    NoCapacity = 5,
    UnsupportedBuild = 6,
    InvalidSpec = 7,
}

/// Immediate per-item admission answer to [`SpawnItem`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AdmitDecision {
    Admitted,
    Refused(RefusalReason),
}

/// First per-item answer to [`SpawnBatch`]: fast admit or refuse.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SpawnAdmitReply {
    pub request_id: RequestId,
    pub job_id: JobId,
    pub attempt: Attempt,
    pub decision: AdmitDecision,
}

/// Asynchronous readiness outcome for an admitted [`SpawnItem`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadyOutcome {
    /// Warden control endpoint is live and ready to accept an exec.
    Ready { control_endpoint: String },
    /// Job failed to become interactive.
    Failed { code: i32, message: String },
}

/// Second per-item answer to [`SpawnBatch`]: ready (interactive) or failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpawnReadyEvent {
    pub request_id: RequestId,
    pub job_id: JobId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub outcome: ReadyOutcome,
}

/// Cancel a previously placed `(request_id, attempt)` on a worker.
///
/// Leaves a tombstone on the worker until `deadline_unix_ms` so a delayed
/// `spawn` for the same `(request_id, attempt)` is refused.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CancelRequest {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub request_id: RequestId,
    pub attempt: Attempt,
    /// Tombstone expiration timestamp (matching the original create/resume request deadline).
    pub deadline_unix_ms: u64,
}

/// Outcome of [`CancelRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum CancelStatus {
    /// Not started (or torn down before running); tombstone recorded.
    Cancelled = 0,
    /// Job is already running on this worker.
    Running = 1,
    /// Job already exited on this worker.
    Exited = 2,
}

/// Worker response to [`CancelRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CancelResponse {
    pub request_id: RequestId,
    pub attempt: Attempt,
    pub status: CancelStatus,
}

/// Request that a worker deliver termination (SIGTERM, then hard kill after `grace_ms`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TerminateRequest {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub grace_ms: u32,
}

/// Peer-authenticated [`TerminateRequest`] carrying a trailing HMAC-SHA256 [`PeerAuth`] tag
/// computed over [`WorkerMessage::peer_auth_input`] (Issue #419).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AuthenticatedTerminateRequest {
    pub req: TerminateRequest,
    pub auth: PeerAuth,
}

/// Outcome of [`TerminateRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TerminateStatus {
    Delivered = 0,
    AlreadyExited = 1,
    NotFound = 2,
    StaleTerm = 3,
}

/// Worker response to [`TerminateRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TerminateResponse {
    pub job_id: JobId,
    pub status: TerminateStatus,
}

/// Request that a worker cordon itself, refuse new spawns, and flush its exit outbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DrainRequest {
    pub lease_term: LeaseTerm,
    /// Monotonic drain deadline duration in milliseconds from receipt.
    pub deadline_ms: u64,
}

/// Worker response to [`DrainRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DrainResponse {
    pub worker_id: WorkerId,
    pub active_jobs: u32,
    pub pending_exits: u32,
    pub accepted: bool,
}

/// Exit event pushed from the worker's durable exit outbox to the control plane.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExitReport {
    pub lease_term: LeaseTerm,
    pub record: ExitRecord,
    /// The job's result blob, [`BlobId::ZERO`] when the job has none. For an image build, it is
    /// the build's receipt (the build result index, whose references are the final image and then
    /// the build index). For a sandbox, a non-zero result (a SHA-256 index blob with a non-zero
    /// digest) is accepted only on an [`ExitReason::Moved`] exit: when that `Moved` exit ends the
    /// job (a stop, or a move with no open move intent), the log records the result as the job's
    /// last snapshot in the same record as the exit; when a move intent is open, the `Moved` exit
    /// is not terminal and leaves the last snapshot alone. A non-zero result on any other sandbox
    /// exit is refused by the log, both on a first exit and on a terminal exit that cancels a
    /// recorded stop.
    pub result: BlobId,
}

/// Per-shard placement watermark included in [`TelemetryBatch`] so a scheduler
/// shard only drops pending reservations already reflected in worker capacity.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShardWatermark {
    pub shard_id: ShardId,
    pub last_applied_sequence: u64,
}

/// Maximum number of per-job activity samples carried in a single [`TelemetryBatch`].
pub const MAX_TELEMETRY_JOB_ACTIVITY: usize = 16_384;

/// Authoritative per-job dataplane last-activity timestamp reported in [`TelemetryBatch`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct JobActivitySample {
    pub job_id: JobId,
    /// Wall-clock Unix timestamp in milliseconds of the most recent dataplane activity
    /// (network, console I/O, exec, or filesystem proxy) observed by the worker for `job_id`.
    pub last_active_ms: u64,
}

/// Periodic batched worker capacity, locality, spot exposure, and watermark telemetry.
///
/// **Draining authority:** `draining` and `drain_deadline_ms` here are the worker's
/// advisory, low-latency signals to scheduler shards so schedulers can stop placing new
/// jobs immediately (for example upon receiving a spot reclaim notice) without waiting
/// for the next lease renewal or membership event fan-out. Membership's authoritative
/// draining state is driven by [`LeaseRenewRequest`] and explicit membership cordon
/// RPCs; when `TelemetryBatch` and membership disagree, membership is authoritative, and
/// a worker reporting `draining = true` in `TelemetryBatch` must also report
/// `draining = true` on its next [`LeaseRenewRequest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TelemetryBatch {
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    pub region_id: u16,
    pub az_id: u16,
    pub vpc_id: u32,
    pub free_cpu_millis: u32,
    pub free_memory_mib: u32,
    pub active_jobs: u32,
    pub pending_exits: u32,
    /// Advisory draining flag for scheduler shards (see type-level authority note).
    pub draining: bool,
    /// Advisory monotonic remaining drain deadline duration in milliseconds (`0` if unset;
    /// never a wall-clock timestamp; see type-level authority note).
    pub drain_deadline_ms: u64,
    pub reclaim_notice_received: bool,
    /// Advisory monotonic remaining reclaim deadline duration in milliseconds (`0` if unset).
    pub reclaim_deadline_ms: u64,
    pub exposure_bytes: u64,
    pub drain_rate_bps: u64,
    pub watermarks: Vec<ShardWatermark>,
    /// Authoritative per-job dataplane last-activity timestamps for active jobs on this worker.
    pub job_activity: Vec<JobActivitySample>,
}

/// Request from a worker to renew its monotonic lease and authoritatively report draining.
///
/// **Draining authority:** Together with explicit membership cordon RPCs, `draining` and
/// `drain_until_ms` in this message are what the membership service believes and persists.
/// When a worker's advisory [`TelemetryBatch::draining`] disagrees with membership,
/// membership's state (updated via this message and explicit cordons) is authoritative.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LeaseRenewRequest {
    pub worker_id: WorkerId,
    pub current_lease_term: LeaseTerm,
    /// Authoritative worker-reported draining state for membership.
    pub draining: bool,
    /// Authoritative worker-reported monotonic remaining drain deadline duration in
    /// milliseconds from receipt (`0` if unset; never a wall-clock timestamp).
    pub drain_until_ms: u64,
}

/// Membership answer to [`LeaseRenewRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LeaseRenewResponse {
    pub worker_id: WorkerId,
    pub lease_term: LeaseTerm,
    pub lease_duration_ms: u64,
    pub fence_margin_ms: u64,
    pub accepted: bool,
}

/// Mode for [`SnapshotRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SnapshotMode {
    Fork = 0,
    Stop = 1,
    Pass = 2,
    Move = 3,
}

/// Bitmask of state parts to capture (or captured) in a snapshot.
///
/// Bit positions match `rvisor-blob`'s `SnapshotParts` 1-to-1:
/// - bit 0 (`0x01`): [`Self::FILESYSTEM`] — always required for any requested or committed
///   snapshot (`FILESYSTEM`-only is an image).
/// - bit 1 (`0x02`): [`Self::MEMORY`] — guest address-space memory and kernel/task tables.
/// - bit 2 (`0x04`): [`Self::GPU`] — GPU state and device memory (valid ONLY together with
///   [`Self::MEMORY`]).
/// - bits 3..=7: reserved, must be `0`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct SnapshotParts(pub u8);

impl SnapshotParts {
    /// Empty part set. Valid ONLY on non-[`SnapshotStatus::Committed`] [`SnapshotResponse`]s.
    pub const NONE: Self = Self(0);
    /// Filesystem delta / image layer (always required for requested and committed snapshots).
    pub const FILESYSTEM: Self = Self(1 << 0);
    /// Guest memory + kernel/task tables.
    pub const MEMORY: Self = Self(1 << 1);
    /// GPU state + device memory (valid only when [`Self::MEMORY`] is also set).
    pub const GPU: Self = Self(1 << 2);
    /// Filesystem + guest memory snapshot.
    pub const FS_AND_MEMORY: Self = Self(Self::FILESYSTEM.0 | Self::MEMORY.0);
    /// Filesystem + guest memory + GPU snapshot.
    pub const FULL_GPU: Self = Self(Self::FILESYSTEM.0 | Self::MEMORY.0 | Self::GPU.0);
    /// Mask of all defined part bits in protocol v2.
    pub const KNOWN_MASK: u8 = Self::FILESYSTEM.0 | Self::MEMORY.0 | Self::GPU.0;

    /// Combine two part bitmasks.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Return `true` if all bits in `part` are set.
    pub const fn contains(self, part: Self) -> bool {
        (self.0 & part.0) == part.0
    }

    /// Return `true` if this bitmask contains only [`Self::FILESYSTEM`] (an image).
    pub const fn is_image_only(self) -> bool {
        self.0 == Self::FILESYSTEM.0
    }

    /// Validate that this part bitmask is valid for a requested or committed snapshot.
    pub const fn validate(self) -> Result<Self, WireError> {
        self.validate_for_field("snapshot_parts")
    }

    /// Validate against protocol v2 part rules, tagging any error with `field`.
    pub const fn validate_for_field(self, field: &'static str) -> Result<Self, WireError> {
        if (self.0 & !Self::KNOWN_MASK) != 0 {
            return Err(WireError::NonZeroReserved(field));
        }
        if !self.contains(Self::FILESYSTEM) {
            return Err(WireError::InvalidField(field));
        }
        if self.contains(Self::GPU) && !self.contains(Self::MEMORY) {
            return Err(WireError::InvalidField(field));
        }
        Ok(self)
    }
}

/// Request from the control plane or autoscaler for a worker to snapshot a running job.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SnapshotRequest {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub mode: SnapshotMode,
    /// Which state parts to capture ([`SnapshotParts::FILESYSTEM`] always required;
    /// [`SnapshotParts::GPU`] requires [`SnapshotParts::MEMORY`]).
    pub parts: SnapshotParts,
}

/// Peer-authenticated [`SnapshotRequest`] carrying a trailing HMAC-SHA256 [`PeerAuth`] tag
/// computed over [`WorkerMessage::peer_auth_input`] (Issue #419).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AuthenticatedSnapshotRequest {
    pub req: SnapshotRequest,
    pub auth: PeerAuth,
}

/// Outcome of [`SnapshotRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum SnapshotStatus {
    Committed = 0,
    NotFound = 1,
    AlreadyExited = 2,
    StaleTerm = 3,
    Failed = 4,
}

/// Worker response to [`SnapshotRequest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotResponse {
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub status: SnapshotStatus,
    /// State parts actually captured. Must pass [`SnapshotParts::validate`] when
    /// `status == SnapshotStatus::Committed`, and must be [`SnapshotParts::NONE`] otherwise.
    pub captured_parts: SnapshotParts,
    pub manifest: BlobId,
    pub dirty_bytes: u64,
    pub message: String,
    /// Curated Vivid CPU generation tag baked into this snapshot (`#2156`), if any.
    pub vivid_cpu_tag: Option<String>,
    /// Host/clamped Vivid machine view digest baked into this snapshot (`#2156`), or all zeros.
    pub vivid_machine_view_digest: Digest,
}

/// Outcome of [`ConsoleAttachRequest`] and [`ConsoleReadRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ConsoleStatus {
    Ok = 0,
    /// The worker does not host that job under that epoch, or a term did not match.
    /// One answer for all of them, so the reply tells an unauthenticated peer nothing.
    NotFound = 1,
    /// The job is known but its console is not held: the worker restarted since it
    /// was spawned, runs with inherited warden stdout, or has dropped the output.
    NoConsole = 2,
    /// Too many attached streams.
    Busy = 3,
}

/// Ask a worker for a job's console stream, on the worker's inbound listener.
///
/// Fenced like [`TerminateRequest`], except that it never advances a term. After a
/// [`ConsoleAttachResponse`] with [`ConsoleStatus::Ok`] the connection carries
/// [`crate::console`] frames in both directions and no further worker messages.
///
/// Authentication: `auth` is the [`crate::peer_auth`] MAC under the key the API and the worker
/// share (`--peer-key-file`). A worker with a key answers a bad MAC as it answers an unknown job;
/// one without a key serves console requests only to loopback peers.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ConsoleAttachRequest {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    /// First output byte wanted; the stream starts later if the worker dropped it.
    pub offset: u64,
    /// [`crate::peer_auth`] MAC over this request; zeros when the sender has no peer key.
    pub auth: PeerAuth,
}

/// Worker response to [`ConsoleAttachRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ConsoleAttachResponse {
    pub job_id: JobId,
    pub status: ConsoleStatus,
}

/// Ask a worker for the output it holds for a job, running or exited.
/// Fenced and rolled out like [`ConsoleAttachRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ConsoleReadRequest {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub offset: u64,
    pub max_len: u32,
    /// As [`ConsoleAttachRequest::auth`].
    pub auth: PeerAuth,
}

/// Worker response to [`ConsoleReadRequest`]: `data` starts at `offset`, which is
/// later than asked if the worker dropped the bytes before it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsoleReadResponse {
    pub job_id: JobId,
    pub status: ConsoleStatus,
    pub offset: u64,
    pub data: Vec<u8>,
}

/// Request from the control plane for a worker to deliver a [`RuntimeMaintenanceNotice`]
/// to a supervised running sandbox (`#2903`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceNoticeRequest {
    pub job_id: JobId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub notice: RuntimeMaintenanceNotice,
}

/// Outcome of [`MaintenanceNoticeRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum MaintenanceNoticeStatus {
    Delivered = 0,
    NotFound = 1,
    Failed = 2,
}

/// Worker response to [`MaintenanceNoticeRequest`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceNoticeResponse {
    pub job_id: JobId,
    pub status: MaintenanceNoticeStatus,
}

/// Operation dispatched through [`WorkerExecHandleRequest`] (`#2894`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerExecHandleOp {
    /// Start a managed streaming/background guest exec session.
    Start(RuntimeExecStart),
    /// Poll the current state and buffered output counters of a managed exec session.
    Poll { exec_id: u64 },
    /// Read a bounded slice of buffered stdout/stderr from a managed exec session.
    Output {
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: u32,
    },
    /// Send a POSIX signal (`1..=64`) to a running managed exec session.
    Kill { exec_id: u64, signo: i32 },
    /// Subscribe to live output and completion events for a managed exec session.
    Subscribe {
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
    },
}

/// Request from the API front to a worker's `--listen` port for a managed exec handle (`#2894`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerExecHandleRequest {
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub op: WorkerExecHandleOp,
    /// [`crate::peer_auth`] MAC over this request; zeros when the sender has no peer key.
    pub auth: PeerAuth,
}

/// Outcome carried by [`WorkerExecHandleResponse`] (`#2894`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerExecHandleResult {
    Started {
        exec_id: u64,
        pid: u32,
    },
    Status(RuntimeExecStatus),
    Output(RuntimeExecOutputSlice),
    KillAck,
    /// Subscription accepted; followed by [`WorkerMessage::ExecStreamEvent`] frames until `Done`.
    Subscribed,
    Error {
        code: i32,
        message: String,
    },
}

/// Worker reply to [`WorkerExecHandleRequest`] (`#2894`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerExecHandleResponse {
    pub job_id: JobId,
    pub result: WorkerExecHandleResult,
}

/// Direct sandbox filesystem request forwarded from the API to a worker (`#2893`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerFsRequest {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub request: RuntimeFsRequest,
    /// [`crate::peer_auth`] MAC over this request; zeros when the sender has no peer key.
    pub auth: PeerAuth,
}

/// Outcome carried by [`WorkerFsResponse`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerFsOutcome {
    Response(RuntimeFsResponse),
    Error { code: i32, message: String },
}

/// Worker reply to [`WorkerFsRequest`] (`#2893`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerFsResponse {
    pub job_id: JobId,
    pub outcome: WorkerFsOutcome,
}

/// Request from the API to read one sandbox attempt's bounded CPU/memory time series (`#1543`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerJobSeriesRequest {
    pub lease_term: LeaseTerm,
    pub job_id: JobId,
    pub attempt: Attempt,
    pub t0_unix_ms: u64,
    pub t1_unix_ms: u64,
    /// [`crate::peer_auth`] MAC over this request; zeros when the sender has no peer key.
    pub auth: PeerAuth,
}

/// Outcome discriminator of [`WorkerJobSeriesResponse`] (`#1543`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum WorkerJobSeriesStatus {
    Points = 1,
    NeverSampled = 2,
    Expired = 3,
    RuntimeHasNoCgroup = 4,
    Unauthorized = 5,
}

/// One sampled CPU/memory point from the worker's `job_series` (`#1727`, `#1543`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WorkerJobSeriesPoint {
    pub t_unix_ms: u64,
    pub cpu_usec_total: u64,
    pub memory_bytes: u64,
    pub memory_peak_bytes: u64,
}

/// Worker reply to [`WorkerJobSeriesRequest`] (`#1543`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerJobSeriesResponse {
    pub job_id: JobId,
    pub attempt: Attempt,
    pub status: WorkerJobSeriesStatus,
    pub epoch: PlacementEpoch,
    pub interval_ms: u64,
    pub peaks_sampled: bool,
    pub points: Vec<WorkerJobSeriesPoint>,
}

/// All worker API messages framed with [`FrameHeader`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerMessage {
    ExecRequest(crate::WorkerExecRequest),
    ExecResponse(crate::WorkerExecResponse),
    JoinRequest(JoinRequest),
    JoinResponse(JoinResponse),
    SpawnBatch(SpawnBatch),
    SpawnAdmitReply(SpawnAdmitReply),
    SpawnReadyEvent(SpawnReadyEvent),
    CancelRequest(CancelRequest),
    CancelResponse(CancelResponse),
    TerminateRequest(TerminateRequest),
    TerminateResponse(TerminateResponse),
    DrainRequest(DrainRequest),
    DrainResponse(DrainResponse),
    ExitReport(ExitReport),
    ExitAck {
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
    },
    /// Added in wire protocol v2.
    TelemetryBatch(TelemetryBatch),
    /// Added in wire protocol v2.
    LeaseRenewRequest(LeaseRenewRequest),
    /// Added in wire protocol v2.
    LeaseRenewResponse(LeaseRenewResponse),
    /// Added in wire protocol v2.
    SnapshotRequest(SnapshotRequest),
    /// Added in wire protocol v2.
    SnapshotResponse(SnapshotResponse),
    /// Added in wire protocol v3 (see [`ConsoleAttachRequest`] for the rollout rule).
    ConsoleAttachRequest(ConsoleAttachRequest),
    ConsoleAttachResponse(ConsoleAttachResponse),
    ConsoleReadRequest(ConsoleReadRequest),
    ConsoleReadResponse(ConsoleReadResponse),
    /// Peer-authenticated terminate request (Issue #419).
    AuthenticatedTerminateRequest(AuthenticatedTerminateRequest),
    /// Peer-authenticated snapshot request (Issue #419).
    AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest),
    /// Deliver a graceful maintenance notice to a running sandbox (`#2903`).
    MaintenanceNoticeRequest(MaintenanceNoticeRequest),
    /// Worker reply to [`Self::MaintenanceNoticeRequest`] (`#2903`).
    MaintenanceNoticeResponse(MaintenanceNoticeResponse),
    /// Managed streaming/background exec handle request (`#2894`).
    ExecHandleRequest(WorkerExecHandleRequest),
    /// Worker reply to [`Self::ExecHandleRequest`] (`#2894`).
    ExecHandleResponse(WorkerExecHandleResponse),
    /// Live streaming event following [`WorkerExecHandleResult::Subscribed`] (`#2894`).
    ExecStreamEvent(RuntimeExecStreamEvent),
    /// Direct sandbox filesystem request (`#2893`).
    FsRequest(WorkerFsRequest),
    /// Direct sandbox filesystem response (`#2893`).
    FsResponse(WorkerFsResponse),
    /// Server-to-client data chunk for an open filesystem read stream (`#2893`).
    FsDataChunk {
        stream_id: u64,
        data: Vec<u8>,
        eof: bool,
    },
    /// Client-to-server data chunk for an open filesystem write stream (`#2893`).
    FsWriteChunk {
        stream_id: u64,
        data: Vec<u8>,
        finish: bool,
    },
    /// Server-to-client notification for an active filesystem watch (`#2893`).
    FsWatchEvent(RuntimeFsWatchEvent),
    /// Client-to-server close of an active filesystem watch (`#2893`).
    FsWatchClose {
        watch_id: u64,
    },
    /// Request one sandbox attempt's bounded CPU/memory time series (`#1543`).
    JobSeriesRequest(WorkerJobSeriesRequest),
    /// Worker reply carrying bounded CPU/memory time series (`#1543`).
    JobSeriesResponse(WorkerJobSeriesResponse),
}

impl WorkerMessage {
    const MSG_EXEC_REQ: u16 = 25;
    const MSG_EXEC_RESP: u16 = 26;
    const MSG_MAINTENANCE_NOTICE_REQ: u16 = 27;
    const MSG_MAINTENANCE_NOTICE_RESP: u16 = 28;
    const MSG_FS_REQ: u16 = 29;
    const MSG_FS_RESP: u16 = 30;
    const MSG_FS_DATA_CHUNK: u16 = 31;
    const MSG_FS_WRITE_CHUNK: u16 = 32;
    const MSG_FS_WATCH_EVENT: u16 = 33;
    const MSG_FS_WATCH_CLOSE: u16 = 34;
    const MSG_EXEC_HANDLE_REQ: u16 = 35;
    const MSG_EXEC_HANDLE_RESP: u16 = 36;
    const MSG_EXEC_STREAM_EVENT: u16 = 37;
    const MSG_JOB_SERIES_REQ: u16 = 38;
    const MSG_JOB_SERIES_RESP: u16 = 39;
    const MSG_JOIN_REQ: u16 = 1;
    const MSG_JOIN_RESP: u16 = 2;
    const MSG_SPAWN_BATCH: u16 = 3;
    const MSG_SPAWN_ADMIT: u16 = 4;
    const MSG_SPAWN_READY: u16 = 5;
    const MSG_CANCEL_REQ: u16 = 6;
    const MSG_CANCEL_RESP: u16 = 7;
    const MSG_TERMINATE_REQ: u16 = 8;
    const MSG_TERMINATE_RESP: u16 = 9;
    const MSG_DRAIN_REQ: u16 = 10;
    const MSG_DRAIN_RESP: u16 = 11;
    const MSG_EXIT_REPORT: u16 = 12;
    const MSG_EXIT_ACK: u16 = 13;
    const MSG_TELEMETRY_BATCH: u16 = 14;
    const MSG_LEASE_RENEW_REQ: u16 = 15;
    const MSG_LEASE_RENEW_RESP: u16 = 16;
    const MSG_SNAPSHOT_REQ: u16 = 17;
    const MSG_SNAPSHOT_RESP: u16 = 18;
    const MSG_CONSOLE_ATTACH_REQ: u16 = 19;
    const MSG_CONSOLE_ATTACH_RESP: u16 = 20;
    const MSG_CONSOLE_READ_REQ: u16 = 21;
    const MSG_CONSOLE_READ_RESP: u16 = 22;
    const MSG_AUTH_TERMINATE_REQ: u16 = 23;
    const MSG_AUTH_SNAPSHOT_REQ: u16 = 24;

    /// Encode this message with a versioned [`FrameHeader`] at [`PROTOCOL_VERSION`].
    pub fn encode_frame(&self, correlation_id: u64) -> Result<Vec<u8>, WireError> {
        self.encode_frame_with_version(PROTOCOL_VERSION, correlation_id)
    }

    /// Encode this message with an explicit supported wire protocol `version`.
    pub fn encode_frame_with_version(
        &self,
        version: u16,
        correlation_id: u64,
    ) -> Result<Vec<u8>, WireError> {
        if !is_supported_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut payload = Vec::new();
        let msg_type = match self {
            Self::JoinRequest(m) => {
                put_u16(&mut payload, m.min_protocol_version);
                put_u16(&mut payload, m.max_protocol_version);
                put_str(&mut payload, &m.identity)?;
                put_str(&mut payload, &m.listen_addr)?;
                put_str(&mut payload, &m.tunnel_addr)?;
                payload.push(m.probe.arch as u8);
                payload.extend_from_slice(&m.probe.cpu_feature_fingerprint);
                put_u32(&mut payload, m.probe.total_memory_mib);
                put_u32(&mut payload, m.probe.total_cpu_millis);
                m.probe.capabilities().validate()?;
                payload.push(m.probe.capabilities().to_byte());
                payload.push(u8::from(m.probe.reclaimable));
                put_u32(&mut payload, m.probe.reclaim_notice_ms);
                put_u16(&mut payload, m.probe.gpu_count);
                put_u16(&mut payload, m.probe.kernel_major);
                put_u16(&mut payload, m.probe.kernel_minor);
                put_u32(&mut payload, m.probe.page_size_bytes);
                payload.push(m.probe.user_va_bits);
                payload.extend_from_slice(&m.probe.warden_build_digest);
                payload.extend_from_slice(&m.probe.gpu_topology.encode()?);
                if !m.probe.vivid
                    && (m.probe.vivid_machine_view_digest != [0; 32]
                        || !m.probe.vivid_cpu_tags.is_empty())
                {
                    return Err(WireError::InvalidField("host_probe.vivid_cpu_tags"));
                }
                validate_vivid_cpu_tags(&m.probe.vivid_cpu_tags)?;
                payload.extend_from_slice(&m.probe.vivid_machine_view_digest);
                payload.push(m.probe.vivid_cpu_tags.len() as u8);
                for tag in &m.probe.vivid_cpu_tags {
                    put_str(&mut payload, tag)?;
                }
                validate_gpu_classes(&m.probe.gpu_classes)?;
                put_u16(&mut payload, m.probe.gpu_classes.len() as u16);
                for slot in &m.probe.gpu_classes {
                    put_u16(&mut payload, slot.count);
                    put_u16(&mut payload, slot.class.pci_vendor_id);
                    put_u16(&mut payload, slot.class.pci_device_id);
                    put_u32(&mut payload, slot.class.memory_mib);
                    put_str(&mut payload, &slot.model)?;
                    put_str(&mut payload, &slot.class.driver_version)?;
                    put_str(&mut payload, &slot.class.mig_profile)?;
                }
                Self::MSG_JOIN_REQ
            }
            Self::JoinResponse(m) => {
                put_u16(&mut payload, m.negotiated_protocol_version);
                put_u64(&mut payload, m.worker_id);
                put_u64(&mut payload, m.lease_term.0);
                put_u64(&mut payload, m.lease_duration_ms);
                put_u64(&mut payload, m.fence_margin_ms);
                payload.extend_from_slice(&m.tunnel_key);
                put_u32(&mut payload, m.telemetry_interval_ms);
                Self::MSG_JOIN_RESP
            }
            Self::SpawnBatch(m) => {
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                let count = u32::try_from(m.items.len())
                    .map_err(|_| WireError::InvalidField("spawn_batch.items.len"))?;
                put_u32(&mut payload, count);
                for item in &m.items {
                    payload.extend_from_slice(&item.request_id);
                    payload.extend_from_slice(&item.job_id.to_le_bytes());
                    put_u32(&mut payload, item.attempt.0);
                    put_u64(&mut payload, item.epoch.0);
                    match item.source {
                        SpawnSource::Manifest { manifest, spec } => {
                            payload.push(0);
                            payload.extend_from_slice(&manifest.to_bytes());
                            payload.extend_from_slice(&spec.to_bytes());
                        }
                        SpawnSource::ColdBoot { spec } => {
                            payload.push(1);
                            payload.extend_from_slice(&spec.to_bytes());
                        }
                        SpawnSource::Bare { spec } => {
                            payload.push(2);
                            payload.extend_from_slice(&spec.to_bytes());
                        }
                        SpawnSource::ImageBuild { spec } => {
                            payload.push(3);
                            payload.extend_from_slice(&spec.to_bytes());
                        }
                    }
                    payload.push(item.mode as u8);
                    payload.push(item.runtime as u8);
                    put_u32(&mut payload, item.limits.cpu_millis);
                    put_u32(&mut payload, item.limits.memory_mib);
                    put_u64(&mut payload, item.deadline_unix_ms);
                    validate_mesh_ids(&item.mesh_ids)?;
                    put_u64(&mut payload, item.tenant_id);
                    put_u32(&mut payload, item.environment_id);
                    for mesh_id in item.mesh_ids {
                        put_u64(&mut payload, mesh_id);
                    }
                    item.gpu_kind.validate(item.gpu_count)?;
                    put_u16(&mut payload, item.gpu_count);
                    payload.extend_from_slice(&item.gpu_kind.0);
                    if item.sealed_secrets.len() > MAX_SEALED_SECRETS_BYTES {
                        return Err(WireError::InvalidField("spawn_item.sealed_secrets"));
                    }
                    put_u32(&mut payload, item.sealed_secrets.len() as u32);
                    payload.extend_from_slice(&item.sealed_secrets);
                    match &item.vivid_cpu_tag {
                        None => payload.push(0),
                        Some(tag) => {
                            if item.runtime != JobRuntime::Vivid {
                                return Err(WireError::InvalidField("spawn_item.vivid_cpu_tag"));
                            }
                            validate_vivid_cpu_tag(tag)?;
                            payload.push(1);
                            put_str(&mut payload, tag)?;
                        }
                    }
                }
                Self::MSG_SPAWN_BATCH
            }
            Self::SpawnAdmitReply(m) => {
                payload.extend_from_slice(&m.request_id);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u32(&mut payload, m.attempt.0);
                match m.decision {
                    AdmitDecision::Admitted => {
                        payload.push(0);
                        payload.push(0);
                    }
                    AdmitDecision::Refused(reason) => {
                        payload.push(1);
                        payload.push(reason as u8);
                    }
                }
                Self::MSG_SPAWN_ADMIT
            }
            Self::SpawnReadyEvent(m) => {
                payload.extend_from_slice(&m.request_id);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u32(&mut payload, m.attempt.0);
                put_u64(&mut payload, m.epoch.0);
                match &m.outcome {
                    ReadyOutcome::Ready { control_endpoint } => {
                        payload.push(0);
                        put_str(&mut payload, control_endpoint)?;
                    }
                    ReadyOutcome::Failed { code, message } => {
                        payload.push(1);
                        payload.extend_from_slice(&code.to_le_bytes());
                        put_str(&mut payload, message)?;
                    }
                }
                Self::MSG_SPAWN_READY
            }
            Self::CancelRequest(m) => {
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.request_id);
                put_u32(&mut payload, m.attempt.0);
                put_u64(&mut payload, m.deadline_unix_ms);
                Self::MSG_CANCEL_REQ
            }
            Self::CancelResponse(m) => {
                payload.extend_from_slice(&m.request_id);
                put_u32(&mut payload, m.attempt.0);
                payload.push(m.status as u8);
                Self::MSG_CANCEL_RESP
            }
            Self::TerminateRequest(m) => {
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                put_u32(&mut payload, m.grace_ms);
                Self::MSG_TERMINATE_REQ
            }
            Self::TerminateResponse(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                payload.push(m.status as u8);
                Self::MSG_TERMINATE_RESP
            }
            Self::DrainRequest(m) => {
                put_u64(&mut payload, m.lease_term.0);
                put_u64(&mut payload, m.deadline_ms);
                Self::MSG_DRAIN_REQ
            }
            Self::DrainResponse(m) => {
                put_u64(&mut payload, m.worker_id);
                put_u32(&mut payload, m.active_jobs);
                put_u32(&mut payload, m.pending_exits);
                payload.push(u8::from(m.accepted));
                Self::MSG_DRAIN_RESP
            }
            Self::ExitReport(m) => {
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.record.encode()?);
                payload.extend_from_slice(&m.result.to_bytes());
                Self::MSG_EXIT_REPORT
            }
            Self::ExitAck {
                job_id,
                attempt,
                epoch,
            } => {
                payload.extend_from_slice(&job_id.to_le_bytes());
                put_u32(&mut payload, attempt.0);
                put_u64(&mut payload, epoch.0);
                Self::MSG_EXIT_ACK
            }
            Self::TelemetryBatch(m) => {
                put_u64(&mut payload, m.worker_id);
                put_u64(&mut payload, m.lease_term.0);
                put_u16(&mut payload, m.region_id);
                put_u16(&mut payload, m.az_id);
                put_u32(&mut payload, m.vpc_id);
                put_u32(&mut payload, m.free_cpu_millis);
                put_u32(&mut payload, m.free_memory_mib);
                put_u32(&mut payload, m.active_jobs);
                put_u32(&mut payload, m.pending_exits);
                payload.push(u8::from(m.draining));
                put_u64(&mut payload, m.drain_deadline_ms);
                payload.push(u8::from(m.reclaim_notice_received));
                put_u64(&mut payload, m.reclaim_deadline_ms);
                put_u64(&mut payload, m.exposure_bytes);
                put_u64(&mut payload, m.drain_rate_bps);
                let count = u32::try_from(m.watermarks.len())
                    .map_err(|_| WireError::InvalidField("telemetry_batch.watermarks.len"))?;
                put_u32(&mut payload, count);
                for wm in &m.watermarks {
                    put_u16(&mut payload, wm.shard_id);
                    put_u64(&mut payload, wm.last_applied_sequence);
                }
                if m.job_activity.len() > MAX_TELEMETRY_JOB_ACTIVITY {
                    return Err(WireError::InvalidField("telemetry_batch.job_activity.len"));
                }
                let activity_count = u32::try_from(m.job_activity.len())
                    .map_err(|_| WireError::InvalidField("telemetry_batch.job_activity.len"))?;
                put_u32(&mut payload, activity_count);
                for sample in &m.job_activity {
                    payload.extend_from_slice(&sample.job_id.to_le_bytes());
                    put_u64(&mut payload, sample.last_active_ms);
                }
                Self::MSG_TELEMETRY_BATCH
            }
            Self::LeaseRenewRequest(m) => {
                put_u64(&mut payload, m.worker_id);
                put_u64(&mut payload, m.current_lease_term.0);
                payload.push(u8::from(m.draining));
                put_u64(&mut payload, m.drain_until_ms);
                Self::MSG_LEASE_RENEW_REQ
            }
            Self::LeaseRenewResponse(m) => {
                put_u64(&mut payload, m.worker_id);
                put_u64(&mut payload, m.lease_term.0);
                put_u64(&mut payload, m.lease_duration_ms);
                put_u64(&mut payload, m.fence_margin_ms);
                payload.push(u8::from(m.accepted));
                Self::MSG_LEASE_RENEW_RESP
            }
            Self::SnapshotRequest(m) => {
                let parts = m.parts.validate_for_field("snapshot_request.parts")?;
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                payload.push(m.mode as u8);
                payload.push(parts.0);
                Self::MSG_SNAPSHOT_REQ
            }
            Self::SnapshotResponse(m) => {
                let captured_parts = validate_response_captured_parts(m.status, m.captured_parts)?;
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                payload.push(m.status as u8);
                payload.push(captured_parts.0);
                payload.extend_from_slice(&m.manifest.to_bytes());
                put_u64(&mut payload, m.dirty_bytes);
                put_str(&mut payload, &m.message)?;
                match &m.vivid_cpu_tag {
                    None => payload.push(0),
                    Some(tag) => {
                        validate_vivid_cpu_tag(tag)?;
                        payload.push(1);
                        put_str(&mut payload, tag)?;
                    }
                }
                payload.extend_from_slice(&m.vivid_machine_view_digest);
                Self::MSG_SNAPSHOT_RESP
            }
            Self::ExecRequest(m) => {
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                payload.extend_from_slice(&m.request_id);
                put_u64(&mut payload, m.issued_unix_ms);
                m.exec.encode(&mut payload)?;
                payload.extend_from_slice(&m.auth);
                Self::MSG_EXEC_REQ
            }
            Self::ExecResponse(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                m.result.encode(&mut payload)?;
                Self::MSG_EXEC_RESP
            }
            Self::ConsoleAttachRequest(m) => {
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                put_u64(&mut payload, m.offset);
                payload.extend_from_slice(&m.auth);
                Self::MSG_CONSOLE_ATTACH_REQ
            }
            Self::ConsoleAttachResponse(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                payload.push(m.status as u8);
                Self::MSG_CONSOLE_ATTACH_RESP
            }
            Self::ConsoleReadRequest(m) => {
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                put_u64(&mut payload, m.offset);
                put_u32(&mut payload, m.max_len);
                payload.extend_from_slice(&m.auth);
                Self::MSG_CONSOLE_READ_REQ
            }
            Self::ConsoleReadResponse(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                payload.push(m.status as u8);
                put_u64(&mut payload, m.offset);
                payload.extend_from_slice(&m.data);
                Self::MSG_CONSOLE_READ_RESP
            }
            Self::AuthenticatedTerminateRequest(m) => {
                put_u64(&mut payload, m.req.leader_term.0);
                put_u64(&mut payload, m.req.lease_term.0);
                payload.extend_from_slice(&m.req.job_id.to_le_bytes());
                put_u64(&mut payload, m.req.epoch.0);
                put_u32(&mut payload, m.req.grace_ms);
                payload.extend_from_slice(&m.auth);
                Self::MSG_AUTH_TERMINATE_REQ
            }
            Self::AuthenticatedSnapshotRequest(m) => {
                let parts = m.req.parts.validate_for_field("snapshot_request.parts")?;
                put_u64(&mut payload, m.req.leader_term.0);
                put_u64(&mut payload, m.req.lease_term.0);
                payload.extend_from_slice(&m.req.job_id.to_le_bytes());
                put_u64(&mut payload, m.req.epoch.0);
                payload.push(m.req.mode as u8);
                payload.push(parts.0);
                payload.extend_from_slice(&m.auth);
                Self::MSG_AUTH_SNAPSHOT_REQ
            }
            Self::MaintenanceNoticeRequest(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u32(&mut payload, m.attempt.0);
                put_u64(&mut payload, m.epoch.0);
                m.notice.encode(&mut payload)?;
                Self::MSG_MAINTENANCE_NOTICE_REQ
            }
            Self::MaintenanceNoticeResponse(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                payload.push(m.status as u8);
                Self::MSG_MAINTENANCE_NOTICE_RESP
            }
            Self::ExecHandleRequest(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                match &m.op {
                    WorkerExecHandleOp::Start(start) => {
                        payload.push(0);
                        start.encode(&mut payload)?;
                    }
                    WorkerExecHandleOp::Poll { exec_id } => {
                        payload.push(1);
                        put_u64(&mut payload, *exec_id);
                    }
                    WorkerExecHandleOp::Output {
                        exec_id,
                        stdout_offset,
                        stderr_offset,
                        max_bytes,
                    } => {
                        if *max_bytes as usize > MAX_EXEC_OUTPUT_BYTES {
                            return Err(WireError::InvalidField("worker_exec_handle.max_bytes"));
                        }
                        payload.push(2);
                        put_u64(&mut payload, *exec_id);
                        put_u64(&mut payload, *stdout_offset);
                        put_u64(&mut payload, *stderr_offset);
                        put_u32(&mut payload, *max_bytes);
                    }
                    WorkerExecHandleOp::Kill { exec_id, signo } => {
                        if !(1..=64).contains(signo) {
                            return Err(WireError::InvalidField("worker_exec_handle.signo"));
                        }
                        payload.push(3);
                        put_u64(&mut payload, *exec_id);
                        payload.extend_from_slice(&signo.to_le_bytes());
                    }
                    WorkerExecHandleOp::Subscribe {
                        exec_id,
                        stdout_offset,
                        stderr_offset,
                    } => {
                        payload.push(4);
                        put_u64(&mut payload, *exec_id);
                        put_u64(&mut payload, *stdout_offset);
                        put_u64(&mut payload, *stderr_offset);
                    }
                }
                payload.extend_from_slice(&m.auth);
                Self::MSG_EXEC_HANDLE_REQ
            }
            Self::ExecHandleResponse(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                match &m.result {
                    WorkerExecHandleResult::Started { exec_id, pid } => {
                        payload.push(0);
                        put_u64(&mut payload, *exec_id);
                        put_u32(&mut payload, *pid);
                    }
                    WorkerExecHandleResult::Status(status) => {
                        payload.push(1);
                        status.encode(&mut payload)?;
                    }
                    WorkerExecHandleResult::Output(slice) => {
                        payload.push(2);
                        slice.encode(&mut payload)?;
                    }
                    WorkerExecHandleResult::KillAck => {
                        payload.push(3);
                    }
                    WorkerExecHandleResult::Subscribed => {
                        payload.push(4);
                    }
                    WorkerExecHandleResult::Error { code, message } => {
                        if message.len() > MAX_EXEC_ERROR_LEN {
                            return Err(WireError::InvalidField(
                                "worker_exec_handle_result.message",
                            ));
                        }
                        payload.push(5);
                        payload.extend_from_slice(&code.to_le_bytes());
                        put_str(&mut payload, message)?;
                    }
                }
                Self::MSG_EXEC_HANDLE_RESP
            }
            Self::ExecStreamEvent(event) => {
                event.encode(&mut payload)?;
                Self::MSG_EXEC_STREAM_EVENT
            }
            Self::FsRequest(m) => {
                put_u64(&mut payload, m.leader_term.0);
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u64(&mut payload, m.epoch.0);
                m.request.encode(&mut payload)?;
                payload.extend_from_slice(&m.auth);
                Self::MSG_FS_REQ
            }
            Self::FsResponse(m) => {
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                match &m.outcome {
                    WorkerFsOutcome::Response(resp) => {
                        payload.push(0);
                        resp.encode(&mut payload)?;
                    }
                    WorkerFsOutcome::Error { code, message } => {
                        payload.push(1);
                        payload.extend_from_slice(&code.to_le_bytes());
                        put_str(&mut payload, message)?;
                    }
                }
                Self::MSG_FS_RESP
            }
            Self::FsDataChunk {
                stream_id,
                data,
                eof,
            } => {
                if data.len() > MAX_FS_CHUNK_BYTES {
                    return Err(WireError::InvalidField("fs_data_chunk.data"));
                }
                put_u64(&mut payload, *stream_id);
                put_u32(&mut payload, data.len() as u32);
                payload.extend_from_slice(data);
                payload.push(u8::from(*eof));
                Self::MSG_FS_DATA_CHUNK
            }
            Self::FsWriteChunk {
                stream_id,
                data,
                finish,
            } => {
                if data.len() > MAX_FS_CHUNK_BYTES {
                    return Err(WireError::InvalidField("fs_write_chunk.data"));
                }
                put_u64(&mut payload, *stream_id);
                put_u32(&mut payload, data.len() as u32);
                payload.extend_from_slice(data);
                payload.push(u8::from(*finish));
                Self::MSG_FS_WRITE_CHUNK
            }
            Self::FsWatchEvent(event) => {
                event.encode(&mut payload)?;
                Self::MSG_FS_WATCH_EVENT
            }
            Self::FsWatchClose { watch_id } => {
                put_u64(&mut payload, *watch_id);
                Self::MSG_FS_WATCH_CLOSE
            }
            Self::JobSeriesRequest(m) => {
                put_u64(&mut payload, m.lease_term.0);
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u32(&mut payload, m.attempt.0);
                put_u64(&mut payload, m.t0_unix_ms);
                put_u64(&mut payload, m.t1_unix_ms);
                payload.extend_from_slice(&m.auth);
                Self::MSG_JOB_SERIES_REQ
            }
            Self::JobSeriesResponse(m) => {
                if m.points.len() > MAX_JOB_SERIES_POINTS {
                    return Err(WireError::InvalidField("job_series_response.points"));
                }
                payload.extend_from_slice(&m.job_id.to_le_bytes());
                put_u32(&mut payload, m.attempt.0);
                payload.push(m.status as u8);
                put_u64(&mut payload, m.epoch.0);
                put_u64(&mut payload, m.interval_ms);
                payload.push(u8::from(m.peaks_sampled));
                put_u32(&mut payload, m.points.len() as u32);
                for pt in &m.points {
                    put_u64(&mut payload, pt.t_unix_ms);
                    put_u64(&mut payload, pt.cpu_usec_total);
                    put_u64(&mut payload, pt.memory_bytes);
                    put_u64(&mut payload, pt.memory_peak_bytes);
                }
                Self::MSG_JOB_SERIES_RESP
            }
        };

        let payload_len =
            u32::try_from(payload.len()).map_err(|_| WireError::InvalidField("payload_len"))?;
        if payload_len > MAX_FRAME_PAYLOAD_LEN {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_FRAME_PAYLOAD_LEN,
            });
        }
        let header = FrameHeader {
            version,
            msg_type,
            payload_len,
            correlation_id,
        };
        let mut frame = Vec::with_capacity(FrameHeader::WIRE_LEN + payload.len());
        frame.extend_from_slice(&header.encode());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    /// Decode a complete frame (`FrameHeader` + payload) into `(header, message)`.
    pub fn decode_frame(bytes: &[u8]) -> Result<(FrameHeader, Self), WireError> {
        let header = FrameHeader::decode(bytes)?;
        let expected_total = FrameHeader::WIRE_LEN + header.payload_len as usize;
        if bytes.len() < expected_total {
            return Err(WireError::BufferTooShort {
                expected: expected_total,
                actual: bytes.len(),
            });
        }
        let payload = &bytes[FrameHeader::WIRE_LEN..expected_total];
        let msg = Self::decode_payload(header.version, header.msg_type, payload)?;
        Ok((header, msg))
    }

    /// Decode a message body given a parsed [`FrameHeader`]'s wire `version` and `msg_type`.
    pub fn decode_payload(version: u16, msg_type: u16, payload: &[u8]) -> Result<Self, WireError> {
        if !is_supported_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let mut cur = Cursor::new(payload);
        let msg = match msg_type {
            Self::MSG_JOIN_REQ => {
                let min_protocol_version = cur.get_u16()?;
                let max_protocol_version = cur.get_u16()?;
                let identity = cur.get_str("join_request.identity")?;
                let listen_addr = cur.get_str("join_request.listen_addr")?;
                let tunnel_addr = cur.get_str("join_request.tunnel_addr")?;
                let arch = match cur.get_u8()? {
                    1 => HostArch::Arm64,
                    2 => HostArch::X86_64,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "host_probe.arch",
                            value: v as u64,
                        });
                    }
                };
                let cpu_feature_fingerprint = cur.get_array::<32>()?;
                let total_memory_mib = cur.get_u32()?;
                let total_cpu_millis = cur.get_u32()?;
                let capabilities = HostCapabilities::from_byte(cur.get_u8()?)?;
                let reclaimable = cur.get_bool("host_probe.reclaimable")?;
                let reclaim_notice_ms = cur.get_u32()?;
                let gpu_count = cur.get_u16()?;
                let kernel_major = cur.get_u16()?;
                let kernel_minor = cur.get_u16()?;
                let page_size_bytes = cur.get_u32()?;
                let user_va_bits = cur.get_u8()?;
                let warden_build_digest = cur.get_array::<32>()?;
                let gpu_topology = crate::GpuTopologySummary::decode(&cur.get_array::<18>()?)?;
                let vivid_machine_view_digest = cur.get_array::<32>()?;
                let tag_count = usize::from(cur.get_u8()?);
                if tag_count > MAX_VIVID_CPU_TAGS {
                    return Err(WireError::InvalidField("host_probe.vivid_cpu_tags"));
                }
                let mut vivid_cpu_tags = Vec::with_capacity(tag_count);
                for _ in 0..tag_count {
                    vivid_cpu_tags.push(cur.get_str("host_probe.vivid_cpu_tags")?);
                }
                if !capabilities.vivid
                    && (vivid_machine_view_digest != [0; 32] || !vivid_cpu_tags.is_empty())
                {
                    return Err(WireError::InvalidField("host_probe.vivid_cpu_tags"));
                }
                validate_vivid_cpu_tags(&vivid_cpu_tags)?;
                let count = cur.get_u16()? as usize;
                if count > MAX_GPU_SLOT_CLASSES {
                    return Err(WireError::InvalidField(GPU_CLASSES_FIELD));
                }
                let mut gpu_classes = Vec::with_capacity(count);
                for _ in 0..count {
                    let count = cur.get_u16()?;
                    let pci_vendor_id = cur.get_u16()?;
                    let pci_device_id = cur.get_u16()?;
                    let memory_mib = cur.get_u32()?;
                    let model = cur.get_gpu_class_str()?;
                    gpu_classes.push(GpuSlotClass {
                        class: GpuClass {
                            pci_vendor_id,
                            pci_device_id,
                            memory_mib,
                            driver_version: cur.get_gpu_class_str()?,
                            mig_profile: cur.get_gpu_class_str()?,
                        },
                        model,
                        count,
                    });
                }
                validate_gpu_classes(&gpu_classes)?;
                Self::JoinRequest(JoinRequest {
                    min_protocol_version,
                    max_protocol_version,
                    identity,
                    listen_addr,
                    tunnel_addr,
                    probe: HostProbe {
                        arch,
                        cpu_feature_fingerprint,
                        total_memory_mib,
                        total_cpu_millis,
                        has_kvm: capabilities.has_kvm,
                        vivid: capabilities.vivid,
                        vivid_partial_restore: capabilities.vivid_partial_restore,
                        reclaimable,
                        reclaim_notice_ms,
                        gpu_count,
                        kernel_major,
                        kernel_minor,
                        page_size_bytes,
                        user_va_bits,
                        warden_build_digest,
                        gpu_topology,
                        gpu_classes,
                        vivid_machine_view_digest,
                        vivid_cpu_tags,
                    },
                })
            }
            Self::MSG_JOIN_RESP => Self::JoinResponse(JoinResponse {
                negotiated_protocol_version: cur.get_u16()?,
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
                lease_duration_ms: cur.get_u64()?,
                fence_margin_ms: cur.get_u64()?,
                tunnel_key: cur.get_array::<32>()?,
                telemetry_interval_ms: cur.get_u32()?,
            }),
            Self::MSG_SPAWN_BATCH => {
                let leader_term = LeaderTerm(cur.get_u64()?);
                let lease_term = LeaseTerm(cur.get_u64()?);
                let count = cur.get_u32()? as usize;
                let mut items = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let request_id = cur.get_array::<16>()?;
                    let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                    let attempt = Attempt(cur.get_u32()?);
                    let epoch = PlacementEpoch(cur.get_u64()?);
                    let source = match cur.get_u8()? {
                        0 => {
                            let manifest = BlobId::from_bytes(cur.get_array::<33>()?);
                            let spec = BlobId::from_bytes(cur.get_array::<33>()?);
                            SpawnSource::Manifest { manifest, spec }
                        }
                        1 => {
                            let spec = BlobId::from_bytes(cur.get_array::<33>()?);
                            SpawnSource::ColdBoot { spec }
                        }
                        2 => {
                            let spec = BlobId::from_bytes(cur.get_array::<33>()?);
                            SpawnSource::Bare { spec }
                        }
                        3 => {
                            let spec = BlobId::from_bytes(cur.get_array::<33>()?);
                            SpawnSource::ImageBuild { spec }
                        }
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "spawn_item.source",
                                value: v as u64,
                            });
                        }
                    };
                    let mode = match cur.get_u8()? {
                        0 => SpawnMode::Resume,
                        1 => SpawnMode::Clone,
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "spawn_item.mode",
                                value: v as u64,
                            });
                        }
                    };
                    let runtime_byte = cur.get_u8()?;
                    let runtime = JobRuntime::from_u8(runtime_byte).map_err(|_| {
                        WireError::InvalidDiscriminant {
                            field: "spawn_item.runtime",
                            value: runtime_byte as u64,
                        }
                    })?;
                    let limits = JobLimits {
                        cpu_millis: cur.get_u32()?,
                        memory_mib: cur.get_u32()?,
                    };
                    let deadline_unix_ms = cur.get_u64()?;
                    let tenant_id = cur.get_u64()?;
                    let environment_id = cur.get_u32()?;
                    let mut mesh_ids = [0u64; MAX_MESH_MEMBERSHIPS];
                    for slot in &mut mesh_ids {
                        *slot = cur.get_u64()?;
                    }
                    validate_mesh_ids(&mesh_ids)?;
                    let gpu_count = cur.get_u16()?;
                    let gpu_kind = crate::GpuKind(cur.get_array()?);
                    gpu_kind.validate(gpu_count)?;
                    let sealed_len = cur.get_u32()? as usize;
                    if sealed_len > MAX_SEALED_SECRETS_BYTES {
                        return Err(WireError::InvalidField("spawn_item.sealed_secrets"));
                    }
                    let sealed_secrets = cur.get_slice(sealed_len)?.to_vec();
                    let vivid_cpu_tag = match cur.get_u8()? {
                        0 => None,
                        1 => {
                            if runtime != JobRuntime::Vivid {
                                return Err(WireError::InvalidField("spawn_item.vivid_cpu_tag"));
                            }
                            let tag = cur.get_str("spawn_item.vivid_cpu_tag")?;
                            validate_vivid_cpu_tag(&tag)?;
                            Some(tag)
                        }
                        v => {
                            return Err(WireError::InvalidDiscriminant {
                                field: "spawn_item.vivid_cpu_tag",
                                value: u64::from(v),
                            });
                        }
                    };
                    items.push(SpawnItem {
                        gpu_count,
                        gpu_kind,
                        request_id,
                        job_id,
                        attempt,
                        epoch,
                        source,
                        mode,
                        runtime,
                        limits,
                        deadline_unix_ms,
                        tenant_id,
                        environment_id,
                        mesh_ids,
                        sealed_secrets,
                        vivid_cpu_tag,
                    });
                }
                Self::SpawnBatch(SpawnBatch {
                    leader_term,
                    lease_term,
                    items,
                })
            }
            Self::MSG_SPAWN_ADMIT => {
                let request_id = cur.get_array::<16>()?;
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let attempt = Attempt(cur.get_u32()?);
                let tag = cur.get_u8()?;
                let reason_byte = cur.get_u8()?;
                let decision = match tag {
                    0 => {
                        if reason_byte != 0 {
                            return Err(WireError::NonZeroReserved("spawn_admit.reason"));
                        }
                        AdmitDecision::Admitted
                    }
                    1 => {
                        let reason = match reason_byte {
                            1 => RefusalReason::StaleLeaderTerm,
                            2 => RefusalReason::StaleLeaseTerm,
                            3 => RefusalReason::Tombstoned,
                            4 => RefusalReason::Draining,
                            5 => RefusalReason::NoCapacity,
                            6 => RefusalReason::UnsupportedBuild,
                            7 => RefusalReason::InvalidSpec,
                            v => {
                                return Err(WireError::InvalidDiscriminant {
                                    field: "spawn_admit.refusal_reason",
                                    value: v as u64,
                                });
                            }
                        };
                        AdmitDecision::Refused(reason)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "spawn_admit.decision",
                            value: v as u64,
                        });
                    }
                };
                Self::SpawnAdmitReply(SpawnAdmitReply {
                    request_id,
                    job_id,
                    attempt,
                    decision,
                })
            }
            Self::MSG_SPAWN_READY => {
                let request_id = cur.get_array::<16>()?;
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let attempt = Attempt(cur.get_u32()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let outcome = match cur.get_u8()? {
                    0 => ReadyOutcome::Ready {
                        control_endpoint: cur.get_str("spawn_ready.control_endpoint")?,
                    },
                    1 => ReadyOutcome::Failed {
                        code: i32::from_le_bytes(cur.get_array::<4>()?),
                        message: cur.get_str("spawn_ready.message")?,
                    },
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "spawn_ready.outcome",
                            value: v as u64,
                        });
                    }
                };
                Self::SpawnReadyEvent(SpawnReadyEvent {
                    request_id,
                    job_id,
                    attempt,
                    epoch,
                    outcome,
                })
            }
            Self::MSG_CANCEL_REQ => Self::CancelRequest(CancelRequest {
                leader_term: LeaderTerm(cur.get_u64()?),
                lease_term: LeaseTerm(cur.get_u64()?),
                request_id: cur.get_array::<16>()?,
                attempt: Attempt(cur.get_u32()?),
                deadline_unix_ms: cur.get_u64()?,
            }),
            Self::MSG_CANCEL_RESP => {
                let request_id = cur.get_array::<16>()?;
                let attempt = Attempt(cur.get_u32()?);
                let status = match cur.get_u8()? {
                    0 => CancelStatus::Cancelled,
                    1 => CancelStatus::Running,
                    2 => CancelStatus::Exited,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "cancel_response.status",
                            value: v as u64,
                        });
                    }
                };
                Self::CancelResponse(CancelResponse {
                    request_id,
                    attempt,
                    status,
                })
            }
            Self::MSG_TERMINATE_REQ => Self::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(cur.get_u64()?),
                lease_term: LeaseTerm(cur.get_u64()?),
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                grace_ms: cur.get_u32()?,
            }),
            Self::MSG_TERMINATE_RESP => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let status = match cur.get_u8()? {
                    0 => TerminateStatus::Delivered,
                    1 => TerminateStatus::AlreadyExited,
                    2 => TerminateStatus::NotFound,
                    3 => TerminateStatus::StaleTerm,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "terminate_response.status",
                            value: v as u64,
                        });
                    }
                };
                Self::TerminateResponse(TerminateResponse { job_id, status })
            }
            Self::MSG_DRAIN_REQ => Self::DrainRequest(DrainRequest {
                lease_term: LeaseTerm(cur.get_u64()?),
                deadline_ms: cur.get_u64()?,
            }),
            Self::MSG_DRAIN_RESP => Self::DrainResponse(DrainResponse {
                worker_id: cur.get_u64()?,
                active_jobs: cur.get_u32()?,
                pending_exits: cur.get_u32()?,
                accepted: cur.get_bool("drain_response.accepted")?,
            }),
            Self::MSG_EXIT_REPORT => {
                let lease_term = LeaseTerm(cur.get_u64()?);
                let rec_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                let record = ExitRecord::decode(&rec_bytes)?;
                let result = BlobId::from_bytes(cur.get_array::<{ BlobId::WIRE_LEN }>()?);
                Self::ExitReport(ExitReport {
                    lease_term,
                    record,
                    result,
                })
            }
            Self::MSG_EXIT_ACK => Self::ExitAck {
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                attempt: Attempt(cur.get_u32()?),
                epoch: PlacementEpoch(cur.get_u64()?),
            },
            Self::MSG_TELEMETRY_BATCH => {
                let worker_id = cur.get_u64()?;
                let lease_term = LeaseTerm(cur.get_u64()?);
                let region_id = cur.get_u16()?;
                let az_id = cur.get_u16()?;
                let vpc_id = cur.get_u32()?;
                let free_cpu_millis = cur.get_u32()?;
                let free_memory_mib = cur.get_u32()?;
                let active_jobs = cur.get_u32()?;
                let pending_exits = cur.get_u32()?;
                let draining = cur.get_bool("telemetry_batch.draining")?;
                let drain_deadline_ms = cur.get_u64()?;
                let reclaim_notice_received =
                    cur.get_bool("telemetry_batch.reclaim_notice_received")?;
                let reclaim_deadline_ms = cur.get_u64()?;
                let exposure_bytes = cur.get_u64()?;
                let drain_rate_bps = cur.get_u64()?;
                let count = cur.get_u32()? as usize;
                let mut watermarks = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let shard_id = cur.get_u16()?;
                    let last_applied_sequence = cur.get_u64()?;
                    watermarks.push(ShardWatermark {
                        shard_id,
                        last_applied_sequence,
                    });
                }
                let activity_count = cur.get_u32()? as usize;
                if activity_count > MAX_TELEMETRY_JOB_ACTIVITY {
                    return Err(WireError::InvalidField("telemetry_batch.job_activity.len"));
                }
                let needed_bytes = activity_count.saturating_mul(18);
                if cur.remaining() < needed_bytes {
                    return Err(WireError::BufferTooShort {
                        expected: needed_bytes,
                        actual: cur.remaining(),
                    });
                }
                let mut job_activity = Vec::with_capacity(activity_count);
                for _ in 0..activity_count {
                    let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                    let last_active_ms = cur.get_u64()?;
                    job_activity.push(JobActivitySample {
                        job_id,
                        last_active_ms,
                    });
                }
                Self::TelemetryBatch(TelemetryBatch {
                    worker_id,
                    lease_term,
                    region_id,
                    az_id,
                    vpc_id,
                    free_cpu_millis,
                    free_memory_mib,
                    active_jobs,
                    pending_exits,
                    draining,
                    drain_deadline_ms,
                    reclaim_notice_received,
                    reclaim_deadline_ms,
                    exposure_bytes,
                    drain_rate_bps,
                    watermarks,
                    job_activity,
                })
            }
            Self::MSG_LEASE_RENEW_REQ => Self::LeaseRenewRequest(LeaseRenewRequest {
                worker_id: cur.get_u64()?,
                current_lease_term: LeaseTerm(cur.get_u64()?),
                draining: cur.get_bool("lease_renew_request.draining")?,
                drain_until_ms: cur.get_u64()?,
            }),
            Self::MSG_LEASE_RENEW_RESP => Self::LeaseRenewResponse(LeaseRenewResponse {
                worker_id: cur.get_u64()?,
                lease_term: LeaseTerm(cur.get_u64()?),
                lease_duration_ms: cur.get_u64()?,
                fence_margin_ms: cur.get_u64()?,
                accepted: cur.get_bool("lease_renew_response.accepted")?,
            }),
            Self::MSG_SNAPSHOT_REQ => {
                let leader_term = LeaderTerm(cur.get_u64()?);
                let lease_term = LeaseTerm(cur.get_u64()?);
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let mode = match cur.get_u8()? {
                    0 => SnapshotMode::Fork,
                    1 => SnapshotMode::Stop,
                    2 => SnapshotMode::Pass,
                    3 => SnapshotMode::Move,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "snapshot_request.mode",
                            value: v as u64,
                        });
                    }
                };
                let parts =
                    SnapshotParts(cur.get_u8()?).validate_for_field("snapshot_request.parts")?;
                Self::SnapshotRequest(SnapshotRequest {
                    leader_term,
                    lease_term,
                    job_id,
                    epoch,
                    mode,
                    parts,
                })
            }
            Self::MSG_SNAPSHOT_RESP => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let status = match cur.get_u8()? {
                    0 => SnapshotStatus::Committed,
                    1 => SnapshotStatus::NotFound,
                    2 => SnapshotStatus::AlreadyExited,
                    3 => SnapshotStatus::StaleTerm,
                    4 => SnapshotStatus::Failed,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "snapshot_response.status",
                            value: v as u64,
                        });
                    }
                };
                let captured_parts =
                    validate_response_captured_parts(status, SnapshotParts(cur.get_u8()?))?;
                let manifest = BlobId::from_bytes(cur.get_array::<33>()?);
                let dirty_bytes = cur.get_u64()?;
                let message = cur.get_str("snapshot_response.message")?;
                let vivid_cpu_tag = match cur.get_u8()? {
                    0 => None,
                    1 => {
                        let tag = cur.get_str("snapshot_response.vivid_cpu_tag")?;
                        validate_vivid_cpu_tag(&tag)?;
                        Some(tag)
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "snapshot_response.vivid_cpu_tag",
                            value: u64::from(v),
                        });
                    }
                };
                let vivid_machine_view_digest = cur.get_array::<32>()?;
                Self::SnapshotResponse(SnapshotResponse {
                    job_id,
                    epoch,
                    status,
                    captured_parts,
                    manifest,
                    dirty_bytes,
                    message,
                    vivid_cpu_tag,
                    vivid_machine_view_digest,
                })
            }
            Self::MSG_EXEC_REQ => Self::ExecRequest(crate::WorkerExecRequest {
                leader_term: LeaderTerm(cur.get_u64()?),
                lease_term: LeaseTerm(cur.get_u64()?),
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                request_id: cur.get_array::<16>()?,
                issued_unix_ms: cur.get_u64()?,
                exec: crate::RuntimeExec::decode(&mut cur)?,
                auth: cur.get_array::<PEER_AUTH_LEN>()?,
            }),
            Self::MSG_EXEC_RESP => Self::ExecResponse(crate::WorkerExecResponse {
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                result: crate::RuntimeExecResult::decode(&mut cur)?,
            }),
            Self::MSG_CONSOLE_ATTACH_REQ => Self::ConsoleAttachRequest(ConsoleAttachRequest {
                leader_term: LeaderTerm(cur.get_u64()?),
                lease_term: LeaseTerm(cur.get_u64()?),
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                offset: cur.get_u64()?,
                auth: cur.get_array::<PEER_AUTH_LEN>()?,
            }),
            Self::MSG_CONSOLE_ATTACH_RESP => Self::ConsoleAttachResponse(ConsoleAttachResponse {
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                status: get_console_status(&mut cur)?,
            }),
            Self::MSG_CONSOLE_READ_REQ => Self::ConsoleReadRequest(ConsoleReadRequest {
                leader_term: LeaderTerm(cur.get_u64()?),
                lease_term: LeaseTerm(cur.get_u64()?),
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                offset: cur.get_u64()?,
                max_len: cur.get_u32()?,
                auth: cur.get_array::<PEER_AUTH_LEN>()?,
            }),
            Self::MSG_CONSOLE_READ_RESP => Self::ConsoleReadResponse(ConsoleReadResponse {
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                status: get_console_status(&mut cur)?,
                offset: cur.get_u64()?,
                data: cur.get_slice(cur.remaining())?.to_vec(),
            }),
            Self::MSG_AUTH_TERMINATE_REQ => {
                let req = TerminateRequest {
                    leader_term: LeaderTerm(cur.get_u64()?),
                    lease_term: LeaseTerm(cur.get_u64()?),
                    job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                    epoch: PlacementEpoch(cur.get_u64()?),
                    grace_ms: cur.get_u32()?,
                };
                let auth = cur.get_array::<PEER_AUTH_LEN>()?;
                Self::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest { req, auth })
            }
            Self::MSG_AUTH_SNAPSHOT_REQ => {
                let leader_term = LeaderTerm(cur.get_u64()?);
                let lease_term = LeaseTerm(cur.get_u64()?);
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let mode = match cur.get_u8()? {
                    0 => SnapshotMode::Fork,
                    1 => SnapshotMode::Stop,
                    2 => SnapshotMode::Pass,
                    3 => SnapshotMode::Move,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "snapshot_request.mode",
                            value: v as u64,
                        });
                    }
                };
                let parts =
                    SnapshotParts(cur.get_u8()?).validate_for_field("snapshot_request.parts")?;
                let auth = cur.get_array::<PEER_AUTH_LEN>()?;
                Self::AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest {
                    req: SnapshotRequest {
                        leader_term,
                        lease_term,
                        job_id,
                        epoch,
                        mode,
                        parts,
                    },
                    auth,
                })
            }
            Self::MSG_MAINTENANCE_NOTICE_REQ => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let attempt = Attempt(cur.get_u32()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let notice = RuntimeMaintenanceNotice::decode(&mut cur)?;
                Self::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
                    job_id,
                    attempt,
                    epoch,
                    notice,
                })
            }
            Self::MSG_MAINTENANCE_NOTICE_RESP => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let status = match cur.get_u8()? {
                    0 => MaintenanceNoticeStatus::Delivered,
                    1 => MaintenanceNoticeStatus::NotFound,
                    2 => MaintenanceNoticeStatus::Failed,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "maintenance_notice_response.status",
                            value: u64::from(v),
                        });
                    }
                };
                Self::MaintenanceNoticeResponse(MaintenanceNoticeResponse { job_id, status })
            }
            Self::MSG_EXEC_HANDLE_REQ => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let epoch = PlacementEpoch(cur.get_u64()?);
                let op = match cur.get_u8()? {
                    0 => WorkerExecHandleOp::Start(RuntimeExecStart::decode(&mut cur)?),
                    1 => WorkerExecHandleOp::Poll {
                        exec_id: cur.get_u64()?,
                    },
                    2 => {
                        let exec_id = cur.get_u64()?;
                        let stdout_offset = cur.get_u64()?;
                        let stderr_offset = cur.get_u64()?;
                        let max_bytes = cur.get_u32()?;
                        if max_bytes as usize > MAX_EXEC_OUTPUT_BYTES {
                            return Err(WireError::InvalidField("worker_exec_handle.max_bytes"));
                        }
                        WorkerExecHandleOp::Output {
                            exec_id,
                            stdout_offset,
                            stderr_offset,
                            max_bytes,
                        }
                    }
                    3 => {
                        let exec_id = cur.get_u64()?;
                        let signo = i32::from_le_bytes(cur.get_array::<4>()?);
                        if !(1..=64).contains(&signo) {
                            return Err(WireError::InvalidField("worker_exec_handle.signo"));
                        }
                        WorkerExecHandleOp::Kill { exec_id, signo }
                    }
                    4 => WorkerExecHandleOp::Subscribe {
                        exec_id: cur.get_u64()?,
                        stdout_offset: cur.get_u64()?,
                        stderr_offset: cur.get_u64()?,
                    },
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "worker_exec_handle.op",
                            value: u64::from(v),
                        });
                    }
                };
                let auth = cur.get_array::<PEER_AUTH_LEN>()?;
                Self::ExecHandleRequest(WorkerExecHandleRequest {
                    job_id,
                    epoch,
                    op,
                    auth,
                })
            }
            Self::MSG_EXEC_HANDLE_RESP => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let result = match cur.get_u8()? {
                    0 => WorkerExecHandleResult::Started {
                        exec_id: cur.get_u64()?,
                        pid: cur.get_u32()?,
                    },
                    1 => WorkerExecHandleResult::Status(RuntimeExecStatus::decode(&mut cur)?),
                    2 => WorkerExecHandleResult::Output(RuntimeExecOutputSlice::decode(&mut cur)?),
                    3 => WorkerExecHandleResult::KillAck,
                    4 => WorkerExecHandleResult::Subscribed,
                    5 => {
                        let code = i32::from_le_bytes(cur.get_array::<4>()?);
                        let len = cur.get_u16()? as usize;
                        if len > MAX_EXEC_ERROR_LEN {
                            return Err(WireError::InvalidField(
                                "worker_exec_handle_result.message",
                            ));
                        }
                        let message = std::str::from_utf8(cur.get_slice(len)?)
                            .map(ToOwned::to_owned)
                            .map_err(|_| {
                                WireError::InvalidField("worker_exec_handle_result.message")
                            })?;
                        WorkerExecHandleResult::Error { code, message }
                    }
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "worker_exec_handle_result",
                            value: u64::from(v),
                        });
                    }
                };
                Self::ExecHandleResponse(WorkerExecHandleResponse { job_id, result })
            }
            Self::MSG_EXEC_STREAM_EVENT => {
                Self::ExecStreamEvent(RuntimeExecStreamEvent::decode(&mut cur)?)
            }
            Self::MSG_FS_REQ => Self::FsRequest(WorkerFsRequest {
                leader_term: LeaderTerm(cur.get_u64()?),
                lease_term: LeaseTerm(cur.get_u64()?),
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                epoch: PlacementEpoch(cur.get_u64()?),
                request: RuntimeFsRequest::decode(&mut cur)?,
                auth: cur.get_array::<PEER_AUTH_LEN>()?,
            }),
            Self::MSG_FS_RESP => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let outcome = match cur.get_u8()? {
                    0 => WorkerFsOutcome::Response(RuntimeFsResponse::decode(&mut cur)?),
                    1 => WorkerFsOutcome::Error {
                        code: i32::from_le_bytes(cur.get_array::<4>()?),
                        message: cur.get_str("worker_fs_response.message")?,
                    },
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "worker_fs_response.outcome",
                            value: u64::from(v),
                        });
                    }
                };
                Self::FsResponse(WorkerFsResponse { job_id, outcome })
            }
            Self::MSG_FS_DATA_CHUNK => {
                let stream_id = cur.get_u64()?;
                let len = cur.get_u32()? as usize;
                if len > MAX_FS_CHUNK_BYTES {
                    return Err(WireError::InvalidField("fs_data_chunk.data"));
                }
                let data = cur.get_slice(len)?.to_vec();
                let eof = cur.get_bool("fs_data_chunk.eof")?;
                Self::FsDataChunk {
                    stream_id,
                    data,
                    eof,
                }
            }
            Self::MSG_FS_WRITE_CHUNK => {
                let stream_id = cur.get_u64()?;
                let len = cur.get_u32()? as usize;
                if len > MAX_FS_CHUNK_BYTES {
                    return Err(WireError::InvalidField("fs_write_chunk.data"));
                }
                let data = cur.get_slice(len)?.to_vec();
                let finish = cur.get_bool("fs_write_chunk.finish")?;
                Self::FsWriteChunk {
                    stream_id,
                    data,
                    finish,
                }
            }
            Self::MSG_FS_WATCH_EVENT => Self::FsWatchEvent(RuntimeFsWatchEvent::decode(&mut cur)?),
            Self::MSG_FS_WATCH_CLOSE => Self::FsWatchClose {
                watch_id: cur.get_u64()?,
            },
            Self::MSG_JOB_SERIES_REQ => Self::JobSeriesRequest(WorkerJobSeriesRequest {
                lease_term: LeaseTerm(cur.get_u64()?),
                job_id: JobId::from_le_bytes(cur.get_array::<10>()?),
                attempt: Attempt(cur.get_u32()?),
                t0_unix_ms: cur.get_u64()?,
                t1_unix_ms: cur.get_u64()?,
                auth: cur.get_array::<PEER_AUTH_LEN>()?,
            }),
            Self::MSG_JOB_SERIES_RESP => {
                let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                let attempt = Attempt(cur.get_u32()?);
                let status = match cur.get_u8()? {
                    1 => WorkerJobSeriesStatus::Points,
                    2 => WorkerJobSeriesStatus::NeverSampled,
                    3 => WorkerJobSeriesStatus::Expired,
                    4 => WorkerJobSeriesStatus::RuntimeHasNoCgroup,
                    5 => WorkerJobSeriesStatus::Unauthorized,
                    v => {
                        return Err(WireError::InvalidDiscriminant {
                            field: "job_series_response.status",
                            value: u64::from(v),
                        });
                    }
                };
                let epoch = PlacementEpoch(cur.get_u64()?);
                let interval_ms = cur.get_u64()?;
                let peaks_sampled = cur.get_bool("job_series_response.peaks_sampled")?;
                let count = cur.get_u32()? as usize;
                if count > MAX_JOB_SERIES_POINTS {
                    return Err(WireError::InvalidField("job_series_response.points"));
                }
                let needed = count.saturating_mul(32);
                if cur.remaining() < needed {
                    return Err(WireError::BufferTooShort {
                        expected: needed,
                        actual: cur.remaining(),
                    });
                }
                let mut points = Vec::with_capacity(count);
                for _ in 0..count {
                    points.push(WorkerJobSeriesPoint {
                        t_unix_ms: cur.get_u64()?,
                        cpu_usec_total: cur.get_u64()?,
                        memory_bytes: cur.get_u64()?,
                        memory_peak_bytes: cur.get_u64()?,
                    });
                }
                Self::JobSeriesResponse(WorkerJobSeriesResponse {
                    job_id,
                    attempt,
                    status,
                    epoch,
                    interval_ms,
                    peaks_sampled,
                    points,
                })
            }
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "frame_header.msg_type",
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

const GPU_CLASSES_FIELD: &str = "host_probe.gpu_classes";

fn validate_gpu_classes(classes: &[GpuSlotClass]) -> Result<(), WireError> {
    let fits = |s: &String| s.len() <= MAX_GPU_CLASS_STRING_LEN;
    let ok = classes.len() <= MAX_GPU_SLOT_CLASSES
        && classes.windows(2).all(|w| w[0].class < w[1].class)
        && classes.iter().all(|slot| {
            let c = &slot.class;
            slot.count != 0 && fits(&slot.model) && fits(&c.driver_version) && fits(&c.mig_profile)
        });
    if ok {
        Ok(())
    } else {
        Err(WireError::InvalidField(GPU_CLASSES_FIELD))
    }
}

fn get_console_status(cur: &mut Cursor<'_>) -> Result<ConsoleStatus, WireError> {
    match cur.get_u8()? {
        0 => Ok(ConsoleStatus::Ok),
        1 => Ok(ConsoleStatus::NotFound),
        2 => Ok(ConsoleStatus::NoConsole),
        3 => Ok(ConsoleStatus::Busy),
        v => Err(WireError::InvalidDiscriminant {
            field: "console.status",
            value: u64::from(v),
        }),
    }
}

fn validate_response_captured_parts(
    status: SnapshotStatus,
    parts: SnapshotParts,
) -> Result<SnapshotParts, WireError> {
    if (parts.0 & !SnapshotParts::KNOWN_MASK) != 0 {
        return Err(WireError::NonZeroReserved(
            "snapshot_response.captured_parts",
        ));
    }
    if status == SnapshotStatus::Committed {
        parts.validate_for_field("snapshot_response.captured_parts")
    } else if parts == SnapshotParts::NONE {
        Ok(parts)
    } else {
        Err(WireError::InvalidField("snapshot_response.captured_parts"))
    }
}

pub(crate) fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_str(out: &mut Vec<u8>, s: &str) -> Result<(), WireError> {
    let len = u16::try_from(s.len()).map_err(|_| WireError::InvalidField("string_len"))?;
    put_u16(out, len);
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

pub(crate) struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub(crate) fn get_slice(&mut self, len: usize) -> Result<&'a [u8], WireError> {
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

    pub(crate) fn get_array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let s = self.get_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    pub(crate) fn get_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.get_array::<1>()?[0])
    }

    pub(crate) fn get_bool(&mut self, field: &'static str) -> Result<bool, WireError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(WireError::InvalidDiscriminant {
                field,
                value: v as u64,
            }),
        }
    }

    pub(crate) fn get_u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    pub(crate) fn get_u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    pub(crate) fn get_u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }

    fn get_gpu_class_str(&mut self) -> Result<String, WireError> {
        let len = self.get_u16()? as usize;
        if len > MAX_GPU_CLASS_STRING_LEN {
            return Err(WireError::InvalidField(GPU_CLASSES_FIELD));
        }
        std::str::from_utf8(self.get_slice(len)?)
            .map(ToOwned::to_owned)
            .map_err(|_| WireError::InvalidField(GPU_CLASSES_FIELD))
    }

    pub(crate) fn get_str(&mut self, field: &'static str) -> Result<String, WireError> {
        let len = self.get_u16()? as usize;
        let bytes = self.get_slice(len)?;
        std::str::from_utf8(bytes)
            .map(ToOwned::to_owned)
            .map_err(|_| WireError::InvalidField(field))
    }
}

#[cfg(test)]
#[path = "worker_test.rs"]
mod tests;
