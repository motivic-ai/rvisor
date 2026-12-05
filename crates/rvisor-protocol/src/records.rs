//! Fixed-layout, versioned log records: create/resume, placement, and exit.

use crate::ids::{
    Attempt, BlobTag, Digest, JobId, PlacementEpoch, PolicyId, ProjectId, RequestId, ShapeClassId,
    WorkerId,
};
use crate::{RECORD_VERSION, WireError, is_supported_record_version};

/// What a job is.
///
/// A job is the unit the control plane creates, places, moves, snapshots, resumes and terminates.
/// The kind says what the control plane does with a job; its [`JobRuntime`] says what isolates it.
/// The worker and the log treat all kinds alike. Anything specific to a kind lives in the spec blob,
/// not in the fixed records.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum JobKind {
    /// A sandbox the user drives directly; it lives until terminated or its deadline.
    #[default]
    Sandbox = 0,
    /// A job that builds a content-addressed image from an `ImageBuildSpec` (`RVBS`) spec blob.
    ImageBuild = 1,
    /// One replica of a function's pool: started from the function's template, serves calls taken
    /// from the pool's queue, and is scaled by the autoscaler. A workflow step runs as a call here.
    Function = 2,
    /// One run of a workflow: its body awaits steps, journals their results, and is paused,
    /// resumed and forked as one job.
    Workflow = 3,
}

impl JobKind {
    /// Discriminant value of [`JobKind::ImageBuild`] (kept for compatibility with callers
    /// referencing the previously reserved constant).
    pub const RESERVED_IMAGE_BUILD: u8 = Self::ImageBuild as u8;

    pub const fn from_u8(value: u8) -> Result<Self, WireError> {
        match value {
            0 => Ok(Self::Sandbox),
            1 => Ok(Self::ImageBuild),
            2 => Ok(Self::Function),
            3 => Ok(Self::Workflow),
            _ => Err(WireError::InvalidDiscriminant {
                field: "create_record.kind",
                value: value as u64,
            }),
        }
    }
}

/// What isolates a job on its worker. One byte of the create record.
///
/// # Rollout rule for a new value
///
/// A new value is written under the unchanged [`crate::RECORD_VERSION`], and a build that does
/// not know it refuses the whole record on decode. Nothing negotiates a record, so the order of
/// the upgrade is the operator's to keep:
///
/// - **Log first, and no way back.** Every voter of every log group runs a build that knows the
///   value before the first create that carries it, and no write-ahead log holding such a record
///   is afterwards opened by an older build. An older replica does not stop: it answers the
///   committed record with an item error while the others create the job, so job tables and
///   sequence counters differ between replicas, and an older leader later hands out a `JobId`
///   that is already taken.
/// - **Then every scheduler**, which decodes create records too: one that does not know the
///   value refuses the record and never places the job.
/// - **Then the API** that admits the value, which is what writes the first such record.
/// - **Workers in any order.** The runtime reaches a worker as [`crate::SpawnItem::runtime`],
///   and a worker says what it runs in its [`crate::HostProbe`]; the scheduler places a job
///   only on a worker that runs its runtime. Until one with room has joined, the job stays
///   pending.
///
/// `Bare` (value 1) is the first value added this way. `Vivid` (value 2) is reserved the same
/// way: every build from this one decodes it and carries it to a worker, and nothing admits,
/// places or runs one yet.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum JobRuntime {
    /// One sandbox under one warden.
    #[default]
    Warden = 0,
    /// A plain process the worker supervises directly, with no isolation: for the fleet
    /// operator's own services only. The API admits it for the admin key alone. Its spec blob
    /// is a cold-boot spec whose image is a data blob holding the executable. It has no
    /// snapshot, so it never names a manifest, is never resumed, and its preemption outcome
    /// must be [`PreemptionOutcome::Terminate`].
    Bare = 1,
    /// One virtual machine under one monitor process, with a guest kernel of its own. Reserved:
    /// the API refuses it as unsupported and the scheduler refuses to place it, until a worker
    /// starts the monitor.
    Vivid = 2,
}

impl JobRuntime {
    pub const fn from_u8(value: u8) -> Result<Self, WireError> {
        match value {
            0 => Ok(Self::Warden),
            1 => Ok(Self::Bare),
            2 => Ok(Self::Vivid),
            _ => Err(WireError::InvalidDiscriminant {
                field: "create_record.runtime",
                value: value as u64,
            }),
        }
    }

    /// Text form used by the HTTP API, the SDK and the CLI.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warden => "warden",
            Self::Bare => "bare",
            Self::Vivid => "vivid",
        }
    }
}

/// Whether a [`JobCreateRequest`] creates a fresh job or resumes an existing one.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum CreateMode {
    /// Allocate a fresh [`JobId`] in the target shard.
    #[default]
    Create = 0,
    /// Resume the existing [`JobId`] named in the record (routed to `job_id.shard`).
    Resume = 1,
}

/// Scheduling and reclaimability tier of a job.
///
/// Stored as a full byte inside [`CreateFlags`] so additional tiers can be added later.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum JobTier {
    /// Runs only on non-reclaimable workers. Never rolled back or preempted for capacity.
    #[default]
    OnDemand = 0,
    /// May run on any worker (reclaimable preferred) with the chosen [`PreemptionOutcome`].
    Spot = 1,
    /// Spot that may wait for low fleet utilization to start, and starts as spot no later than
    /// [`JobCreateRequest::batch_start_deadline_unix_ms`].
    Batch = 2,
}

impl JobTier {
    /// Whether jobs of this tier may run on reclaimable workers and be preempted for capacity.
    pub const fn is_reclaimable(self) -> bool {
        match self {
            Self::OnDemand => false,
            Self::Spot | Self::Batch => true,
        }
    }
}

/// Behaviour requested by a reclaimable-tier ([`JobTier::is_reclaimable`]) job on reclaim or preemption.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum PreemptionOutcome {
    /// Move elsewhere; fall back to stop or last pass if capacity/time runs out.
    #[default]
    Move = 0,
    /// Snapshot and stop; resume later when requested or capacity returns.
    Stop = 1,
    /// Terminate at the deadline with no steady-state pass overhead.
    Terminate = 2,
}

/// Bit-packed 32-bit flags field carried in [`JobCreateRequest`].
///
/// Bit layout:
/// - bit `0`: mode (`0` = [`CreateMode::Create`], `1` = [`CreateMode::Resume`])
/// - bit `1`: region pin (`1` = pinned to affinity region)
/// - bit `2`: sensitive (`1` = non-bursting isolated NUMA-pool sandbox)
/// - bit `3`: reserved (must be `0`, matching `RESERVED_MASK`)
/// - bit `4`: claims manifest (`1` on a [`CreateMode::Create`] = `manifest_digest`, which must be
///   non-zero, becomes the tenant's with this record: the log adds it to the tenant's owned
///   manifests in the step that applies the create, and touches no other job. On a
///   [`CreateMode::Resume`] it claims nothing: the log sets it as it applies the resume, from the
///   record the resume replaces, whatever the request carried, so the job's latest record still
///   says how the job was made)
/// - bit `5`: allow GPU cross-driver snapshot resume (`0` = default off: require exact `GpuClass`
///   including driver version when resuming/cloning a GPU snapshot; `1` = opt-in to cross-driver
///   GPU snapshot resume)
/// - bits `6..=7`: reserved (must be `0`)
/// - bits `8..=15`: [`JobTier`] (1-byte field)
/// - bits `16..=19`: [`PreemptionOutcome`] (4-bit field)
/// - bits `20..=31`: reserved (must be `0`)
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct CreateFlags(pub u32);

impl CreateFlags {
    const MODE_BIT: u32 = 1 << 0;
    const REGION_PIN_BIT: u32 = 1 << 1;
    const SENSITIVE_BIT: u32 = 1 << 2;
    const CLAIMS_MANIFEST_BIT: u32 = 1 << 4;
    const ALLOW_GPU_CROSS_DRIVER_RESUME_BIT: u32 = 1 << 5;
    const TIER_SHIFT: u32 = 8;
    const TIER_MASK: u32 = 0xFF << Self::TIER_SHIFT;
    const OUTCOME_SHIFT: u32 = 16;
    const OUTCOME_MASK: u32 = 0x0F << Self::OUTCOME_SHIFT;
    const RESERVED_MASK: u32 = !(Self::MODE_BIT
        | Self::REGION_PIN_BIT
        | Self::SENSITIVE_BIT
        | Self::CLAIMS_MANIFEST_BIT
        | Self::ALLOW_GPU_CROSS_DRIVER_RESUME_BIT
        | Self::TIER_MASK
        | Self::OUTCOME_MASK);

    /// Construct validated flags from typed fields.
    pub const fn new(
        mode: CreateMode,
        tier: JobTier,
        outcome: PreemptionOutcome,
        region_pinned: bool,
    ) -> Self {
        let mut raw = 0u32;
        if matches!(mode, CreateMode::Resume) {
            raw |= Self::MODE_BIT;
        }
        if region_pinned {
            raw |= Self::REGION_PIN_BIT;
        }
        raw |= (tier as u32) << Self::TIER_SHIFT;
        raw |= (outcome as u32) << Self::OUTCOME_SHIFT;
        Self(raw)
    }

    /// Return the raw 32-bit value.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Return the create-or-resume mode.
    pub const fn mode(self) -> CreateMode {
        if self.0 & Self::MODE_BIT != 0 {
            CreateMode::Resume
        } else {
            CreateMode::Create
        }
    }

    /// Return whether the request is pinned to its affinity region.
    pub const fn region_pinned(self) -> bool {
        self.0 & Self::REGION_PIN_BIT != 0
    }

    /// Return a copy of these flags with the `sensitive` bit (non-bursting isolated NUMA pool)
    /// set or cleared.
    pub const fn with_sensitive(self, sensitive: bool) -> Self {
        if sensitive {
            Self(self.0 | Self::SENSITIVE_BIT)
        } else {
            Self(self.0 & !Self::SENSITIVE_BIT)
        }
    }

    /// Return whether the request asks for a non-bursting isolated NUMA-pool (`sensitive`) sandbox.
    pub const fn is_sensitive(self) -> bool {
        self.0 & Self::SENSITIVE_BIT != 0
    }

    /// Carry the previous record's flags into a new resume.
    pub const fn for_resume(self) -> Self {
        Self(self.0 | Self::MODE_BIT)
    }

    /// Return whether the job's create made its `manifest_digest` the tenant's. On a resume the
    /// log carries the bit over and claims nothing.
    pub const fn claims_manifest(self) -> bool {
        self.0 & Self::CLAIMS_MANIFEST_BIT != 0
    }

    /// Return a copy of these flags with the `claims manifest` bit set or cleared.
    pub const fn with_claims_manifest(self, enabled: bool) -> Self {
        if enabled {
            Self(self.0 | Self::CLAIMS_MANIFEST_BIT)
        } else {
            Self(self.0 & !Self::CLAIMS_MANIFEST_BIT)
        }
    }

    /// Return whether cross-driver-version GPU snapshot resume is explicitly opted in (default `false`).
    pub const fn allow_gpu_cross_driver_resume(self) -> bool {
        self.0 & Self::ALLOW_GPU_CROSS_DRIVER_RESUME_BIT != 0
    }

    /// Return a copy of these flags with the `allow_gpu_cross_driver_resume` bit set or cleared.
    pub const fn with_allow_gpu_cross_driver_resume(self, allow: bool) -> Self {
        if allow {
            Self(self.0 | Self::ALLOW_GPU_CROSS_DRIVER_RESUME_BIT)
        } else {
            Self(self.0 & !Self::ALLOW_GPU_CROSS_DRIVER_RESUME_BIT)
        }
    }

    /// Decode the [`JobTier`].
    pub const fn tier(self) -> Result<JobTier, WireError> {
        match ((self.0 & Self::TIER_MASK) >> Self::TIER_SHIFT) as u8 {
            0 => Ok(JobTier::OnDemand),
            1 => Ok(JobTier::Spot),
            2 => Ok(JobTier::Batch),
            v => Err(WireError::InvalidDiscriminant {
                field: "create_flags.tier",
                value: v as u64,
            }),
        }
    }

    /// Decode the [`PreemptionOutcome`].
    pub const fn preemption_outcome(self) -> Result<PreemptionOutcome, WireError> {
        match ((self.0 & Self::OUTCOME_MASK) >> Self::OUTCOME_SHIFT) as u8 {
            0 => Ok(PreemptionOutcome::Move),
            1 => Ok(PreemptionOutcome::Stop),
            2 => Ok(PreemptionOutcome::Terminate),
            v => Err(WireError::InvalidDiscriminant {
                field: "create_flags.preemption_outcome",
                value: v as u64,
            }),
        }
    }

    /// Validate the reserved bits and enum fields.
    pub const fn validate(self) -> Result<(), WireError> {
        if self.0 & Self::RESERVED_MASK != 0 {
            return Err(WireError::NonZeroReserved("create_flags"));
        }
        if let Err(e) = self.tier() {
            return Err(e);
        }
        if let Err(e) = self.preemption_outcome() {
            return Err(e);
        }
        Ok(())
    }
}

/// 16-byte placement locality hint (remembered worker, AZ, region, or volume locality).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct AffinityHint {
    pub worker_id: WorkerId,
    pub az_id: u32,
    pub region_id: u16,
    pub flags: u16,
}

impl AffinityHint {
    pub const WIRE_LEN: usize = 16;

    pub fn to_le_bytes(self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.worker_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.az_id.to_le_bytes());
        out[12..14].copy_from_slice(&self.region_id.to_le_bytes());
        out[14..16].copy_from_slice(&self.flags.to_le_bytes());
        out
    }

    pub fn from_le_bytes(b: [u8; Self::WIRE_LEN]) -> Self {
        Self {
            worker_id: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            az_id: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            region_id: u16::from_le_bytes(b[12..14].try_into().unwrap()),
            flags: u16::from_le_bytes(b[14..16].try_into().unwrap()),
        }
    }
}

/// Maximum number of mesh memberships carried on a [`JobCreateRequest`] and [`crate::SpawnItem`].
pub const MAX_MESH_MEMBERSHIPS: usize = 4;

/// High bit (`1 << 63`) set on every valid mesh identifier (distinguishing meshes from home network IDs).
pub const MESH_ID_BIT: u64 = 1 << 63;

/// Build a canonical `[u64; MAX_MESH_MEMBERSHIPS]` array from a slice of mesh IDs.
///
/// Refuses any ID without bit 63 ([`MESH_ID_BIT`]) set (including `0`) and refuses more than
/// [`MAX_MESH_MEMBERSHIPS`] distinct IDs. The returned array holds the unique IDs in strictly
/// ascending order followed by zeros in unused slots.
pub fn canonical_mesh_ids(ids: &[u64]) -> Result<[u64; MAX_MESH_MEMBERSHIPS], WireError> {
    let mut out = [0u64; MAX_MESH_MEMBERSHIPS];
    let mut len = 0usize;
    for &id in ids {
        if (id & MESH_ID_BIT) == 0 {
            return Err(WireError::InvalidField(
                "mesh_ids: mesh id must have bit 63 set",
            ));
        }
        if out[..len].contains(&id) {
            continue;
        }
        if len == MAX_MESH_MEMBERSHIPS {
            return Err(WireError::InvalidField(
                "mesh_ids: more than MAX_MESH_MEMBERSHIPS unique mesh ids",
            ));
        }
        out[len] = id;
        len += 1;
    }
    out[..len].sort_unstable();
    Ok(out)
}

/// Validate that `mesh_ids` is in canonical form: strictly ascending used IDs (each with
/// [`MESH_ID_BIT`] set) followed by zeros in all trailing unused slots.
pub fn validate_mesh_ids(mesh_ids: &[u64; MAX_MESH_MEMBERSHIPS]) -> Result<(), WireError> {
    let mut seen_zero = false;
    let mut prev: Option<u64> = None;
    for &id in mesh_ids {
        if id == 0 {
            seen_zero = true;
            continue;
        }
        if seen_zero {
            return Err(WireError::InvalidField(
                "mesh_ids: non-zero id after unused zero slot",
            ));
        }
        if (id & MESH_ID_BIT) == 0 {
            return Err(WireError::InvalidField(
                "mesh_ids: mesh id must have bit 63 set",
            ));
        }
        if let Some(p) = prev
            && id <= p
        {
            return Err(WireError::InvalidField(
                "mesh_ids: ids must be strictly ascending without duplicates",
            ));
        }
        prev = Some(id);
    }
    Ok(())
}

/// Fixed 256-byte (4 cache-line) request-log record for creating or resuming a job.
///
/// Wire layout (little-endian, naturally aligned, zero implicit padding):
/// - `0..2`: `record_version: u16`
/// - `2..3`: `blob_tag: u8` (hash algorithm and class; both digests name index blobs)
/// - `3..4`: `kind: u8` ([`JobKind`]; a resume carries the kind the job was created with)
/// - `4..8`: `shape_class: u32`
/// - `8..16`: `tenant_id: u64`
/// - `16..32`: `request_id: [u8; 16]`
/// - `32..64`: `manifest_digest: [u8; 32]` (zero for cold-boot creates with a spec blob)
/// - `64..96`: `spec_digest: [u8; 32]` (zero if none)
/// - `96..100`: `cpu_millis: u32`
/// - `100..104`: `memory_mib: u32`
/// - `104..112`: `deadline_unix_ms: u64`
/// - `112..116`: `flags: u32` ([`CreateFlags`])
/// - `116..120`: `policy_id: u32`
/// - `120..136`: `affinity_hint: [u8; 16]` ([`AffinityHint`])
/// - `136..146`: `job_id: [u8; 10]` (zero for Create; existing target ID for Resume)
/// - `146..147`: `runtime: u8` ([`JobRuntime`])
/// - `147..149`: `gpu_count: u16`
/// - `149..152`: `reserved: [u8; 3]` (must be zero)
/// - `152..160`: `batch_start_deadline_unix_ms: u64` (non-zero iff the tier is [`JobTier::Batch`])
/// - `160..168`: `expected_incarnation: u64` (resume precondition: `0` = unconstrained legacy
///   resume; non-zero requires [`CreateMode::Resume`] and must match the job's current incarnation)
/// - `168..172`: `environment_id: u32` (environment inside the project; `0` = project default)
/// - `172..176`: `reserved: [u8; 4]` (must be zero)
/// - `176..208`: `mesh_ids: [u64; 4]` (canonical: strictly ascending used IDs with bit 63 set,
///   followed by zeros in unused slots)
/// - `208..224`: `attribution_id: [u8; 16]` (usage attribution record; all zero is "none")
/// - `224..240`: `origin_request_id: [u8; 16]` (zero for Create; on the record a job holds after a
///   Resume, the `request_id` of the Create that made the job)
/// - `240..256`: zero-padded lowercase GPU kind (all zero accepts any kind)
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct JobCreateRequest {
    pub record_version: u16,
    pub blob_tag: BlobTag,
    pub kind: JobKind,
    pub runtime: JobRuntime,
    pub gpu_count: u16,
    pub gpu_kind: crate::GpuKind,
    pub shape_class: ShapeClassId,
    pub tenant_id: ProjectId,
    pub request_id: RequestId,
    pub manifest_digest: Digest,
    pub spec_digest: Digest,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub deadline_unix_ms: u64,
    pub flags: CreateFlags,
    pub policy_id: PolicyId,
    pub affinity_hint: AffinityHint,
    pub job_id: JobId,
    /// Wall-clock Unix ms by which a [`JobTier::Batch`] job starts, as spot if the fleet is still
    /// busy. The API sets it once from the caller's relative `within`, so replays and failovers see
    /// one value. Zero for every other tier. Unrelated to `deadline_unix_ms`, which bounds when the
    /// log still accepts this request.
    pub batch_start_deadline_unix_ms: u64,
    /// Resume precondition: expected job incarnation (`0` = unconstrained legacy resume).
    /// Must be `0` when `flags.mode() == CreateMode::Create`.
    pub expected_incarnation: u64,
    /// Environment inside the project; `0` is the project's default environment.
    pub environment_id: u32,
    /// Mesh memberships in canonical form: strictly ascending used IDs (bit 63 set) followed by
    /// zeros in unused slots.
    pub mesh_ids: [u64; MAX_MESH_MEMBERSHIPS],
    /// Usage attribution record identifier; all zero means "none".
    pub attribution_id: [u8; 16],
    /// The `request_id` of the create that made the job, on the record a job holds after a
    /// resume. The log sets it as it applies the resume, from the record the resume replaces,
    /// whatever the request carried. Zero on a create, whose own `request_id` it is: see
    /// [`Self::creating_request_id`].
    pub origin_request_id: RequestId,
}

const _: () = assert!(JobCreateRequest::WIRE_LEN == 256);

impl JobCreateRequest {
    /// Fixed wire size: 256 bytes (four 64-byte cache lines).
    pub const WIRE_LEN: usize = 256;

    /// The `request_id` of the create that made the job this record belongs to: this record's
    /// own for a create, and the one the log carried onto it for a resume.
    pub const fn creating_request_id(&self) -> RequestId {
        match self.flags.mode() {
            CreateMode::Create => self.request_id,
            CreateMode::Resume => self.origin_request_id,
        }
    }

    /// Validate all record invariants without encoding.
    pub fn validate(&self) -> Result<(), WireError> {
        if !is_supported_record_version(self.record_version) {
            return Err(WireError::UnsupportedVersion(self.record_version));
        }
        validate_create_blob_tag(self.blob_tag, &self.manifest_digest, &self.spec_digest)?;
        self.gpu_kind.validate(self.gpu_count)?;
        self.flags.validate()?;
        validate_batch_start_deadline(self.flags, self.batch_start_deadline_unix_ms)?;
        match self.flags.mode() {
            CreateMode::Create
                if self.flags.claims_manifest() && self.manifest_digest == [0u8; 32] =>
            {
                return Err(WireError::InvalidField(
                    "create_flags.claims_manifest on a create requires a non-zero manifest_digest",
                ));
            }
            CreateMode::Create if !self.job_id.is_zero() => {
                return Err(WireError::InvalidField(
                    "job_id must be zero for CreateMode::Create",
                ));
            }
            CreateMode::Create if self.expected_incarnation != 0 => {
                return Err(WireError::InvalidField(
                    "expected_incarnation must be zero for CreateMode::Create",
                ));
            }
            CreateMode::Create if self.origin_request_id != [0u8; 16] => {
                return Err(WireError::InvalidField(
                    "origin_request_id must be zero for CreateMode::Create",
                ));
            }
            CreateMode::Resume if self.job_id.is_zero() => {
                return Err(WireError::InvalidField(
                    "job_id must be non-zero for CreateMode::Resume",
                ));
            }
            _ => {}
        }
        validate_runtime(
            self.runtime,
            self.flags.mode(),
            self.flags.preemption_outcome()?,
            &self.manifest_digest,
        )?;
        validate_mesh_ids(&self.mesh_ids)?;
        Ok(())
    }

    /// Encode this record into a fixed 256-byte little-endian array.
    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], WireError> {
        self.validate()?;

        let mut buf = [0u8; Self::WIRE_LEN];
        buf[0..2].copy_from_slice(&self.record_version.to_le_bytes());
        buf[2] = self.blob_tag.0;
        buf[3] = self.kind as u8;
        buf[4..8].copy_from_slice(&self.shape_class.to_le_bytes());
        buf[8..16].copy_from_slice(&self.tenant_id.to_le_bytes());
        buf[16..32].copy_from_slice(&self.request_id);
        buf[32..64].copy_from_slice(&self.manifest_digest);
        buf[64..96].copy_from_slice(&self.spec_digest);
        buf[96..100].copy_from_slice(&self.cpu_millis.to_le_bytes());
        buf[100..104].copy_from_slice(&self.memory_mib.to_le_bytes());
        buf[104..112].copy_from_slice(&self.deadline_unix_ms.to_le_bytes());
        buf[112..116].copy_from_slice(&self.flags.0.to_le_bytes());
        buf[116..120].copy_from_slice(&self.policy_id.to_le_bytes());
        buf[120..136].copy_from_slice(&self.affinity_hint.to_le_bytes());
        buf[136..146].copy_from_slice(&self.job_id.to_le_bytes());
        buf[146] = self.runtime as u8;
        buf[147..149].copy_from_slice(&self.gpu_count.to_le_bytes());
        buf[152..160].copy_from_slice(&self.batch_start_deadline_unix_ms.to_le_bytes());
        buf[160..168].copy_from_slice(&self.expected_incarnation.to_le_bytes());
        buf[168..172].copy_from_slice(&self.environment_id.to_le_bytes());
        // buf[172..176] reserved zero
        for (i, mesh_id) in self.mesh_ids.iter().enumerate() {
            let start = 176 + i * 8;
            buf[start..start + 8].copy_from_slice(&mesh_id.to_le_bytes());
        }
        buf[208..224].copy_from_slice(&self.attribution_id);
        buf[224..240].copy_from_slice(&self.origin_request_id);
        buf[240..256].copy_from_slice(&self.gpu_kind.0);
        Ok(buf)
    }

    /// Decode a fixed 256-byte record from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        if bytes.len() > Self::WIRE_LEN {
            return Err(WireError::TrailingBytes(bytes.len() - Self::WIRE_LEN));
        }
        let record_version = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        if !is_supported_record_version(record_version) {
            return Err(WireError::UnsupportedVersion(record_version));
        }
        let blob_tag = BlobTag(bytes[2]);
        let kind = JobKind::from_u8(bytes[3])?;
        let runtime = JobRuntime::from_u8(bytes[146])?;
        if bytes[149..152]
            .iter()
            .chain(&bytes[172..176])
            .any(|&b| b != 0)
        {
            return Err(WireError::NonZeroReserved("create_record.reserved"));
        }

        let manifest_digest: Digest = bytes[32..64].try_into().unwrap();
        let spec_digest: Digest = bytes[64..96].try_into().unwrap();
        let flags = CreateFlags(u32::from_le_bytes(bytes[112..116].try_into().unwrap()));
        let batch_start_deadline_unix_ms = u64::from_le_bytes(bytes[152..160].try_into().unwrap());
        let expected_incarnation = u64::from_le_bytes(bytes[160..168].try_into().unwrap());
        let environment_id = u32::from_le_bytes(bytes[168..172].try_into().unwrap());
        let mut mesh_ids = [0u64; MAX_MESH_MEMBERSHIPS];
        for (i, slot) in mesh_ids.iter_mut().enumerate() {
            let start = 176 + i * 8;
            *slot = u64::from_le_bytes(bytes[start..start + 8].try_into().unwrap());
        }
        let attribution_id: [u8; 16] = bytes[208..224].try_into().unwrap();
        let job_id = JobId::from_le_bytes(bytes[136..146].try_into().unwrap());

        let req = Self {
            record_version,
            blob_tag,
            kind,
            runtime,
            gpu_count: u16::from_le_bytes(bytes[147..149].try_into().unwrap()),
            gpu_kind: crate::GpuKind(bytes[240..256].try_into().unwrap()),
            shape_class: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            tenant_id: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            request_id: bytes[16..32].try_into().unwrap(),
            manifest_digest,
            spec_digest,
            cpu_millis: u32::from_le_bytes(bytes[96..100].try_into().unwrap()),
            memory_mib: u32::from_le_bytes(bytes[100..104].try_into().unwrap()),
            deadline_unix_ms: u64::from_le_bytes(bytes[104..112].try_into().unwrap()),
            flags,
            policy_id: u32::from_le_bytes(bytes[116..120].try_into().unwrap()),
            affinity_hint: AffinityHint::from_le_bytes(bytes[120..136].try_into().unwrap()),
            job_id,
            batch_start_deadline_unix_ms,
            expected_incarnation,
            environment_id,
            mesh_ids,
            attribution_id,
            origin_request_id: bytes[224..240].try_into().unwrap(),
        };
        req.validate()?;
        Ok(req)
    }
}

fn validate_batch_start_deadline(flags: CreateFlags, deadline: u64) -> Result<(), WireError> {
    match (flags.tier()?, deadline) {
        (JobTier::Batch, 0) => Err(WireError::InvalidField(
            "batch_start_deadline_unix_ms must be non-zero for JobTier::Batch",
        )),
        (JobTier::Batch, _) | (JobTier::OnDemand | JobTier::Spot, 0) => Ok(()),
        (JobTier::OnDemand | JobTier::Spot, _) => Err(WireError::InvalidField(
            "batch_start_deadline_unix_ms must be zero unless the tier is JobTier::Batch",
        )),
    }
}

fn validate_create_blob_tag(
    blob_tag: BlobTag,
    manifest_digest: &Digest,
    spec_digest: &Digest,
) -> Result<(), WireError> {
    let has_digest = *manifest_digest != [0u8; 32] || *spec_digest != [0u8; 32];
    if blob_tag.0 == 0 && !has_digest {
        return Ok(());
    }
    blob_tag.algorithm()?;
    if !blob_tag.is_index() {
        return Err(WireError::InvalidField(
            "create_record.blob_tag must have BlobClass::Index",
        ));
    }
    Ok(())
}

fn validate_runtime(
    runtime: JobRuntime,
    mode: CreateMode,
    preemption_outcome: PreemptionOutcome,
    manifest_digest: &Digest,
) -> Result<(), WireError> {
    match runtime {
        JobRuntime::Warden | JobRuntime::Vivid => Ok(()),
        JobRuntime::Bare => {
            match mode {
                CreateMode::Create => {}
                CreateMode::Resume => {
                    return Err(WireError::InvalidField(
                        "a bare job has no snapshot and cannot be resumed",
                    ));
                }
            }
            if *manifest_digest != [0u8; 32] {
                return Err(WireError::InvalidField(
                    "a bare job starts from a spec blob, never a manifest",
                ));
            }
            match preemption_outcome {
                PreemptionOutcome::Terminate => Ok(()),
                PreemptionOutcome::Move | PreemptionOutcome::Stop => Err(WireError::InvalidField(
                    "a bare job cannot be checkpointed; preemption_outcome must be terminate",
                )),
            }
        }
    }
}

/// Kind of a [`PlacementRecord`] committed to the shard log.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum PlacementKind {
    /// Authoritative placement of a job onto a worker.
    #[default]
    Assigned = 0,
    /// Two-phase live-move intent reserving the next placement epoch on the target worker.
    MoveIntent = 1,
    /// Abort of an open [`PlacementKind::MoveIntent`]; source placement stays authoritative.
    MoveAborted = 2,
}

/// Fixed 64-byte (1 cache-line) placement record committed before pushing `spawn`.
///
/// Maps `job_id -> (worker_id, attempt, epoch, network_id, egress_block)` and
/// routes `terminate`, `snapshot`, and edge lookups.
///
/// Wire layout (little-endian, zero implicit padding):
/// - `0..2`: `record_version: u16`
/// - `2..4`: `job_id.shard: u16`
/// - `4..5`: `kind: u8` ([`PlacementKind`])
/// - `5..8`: `reserved: [u8; 3]` (must be zero)
/// - `8..16`: `job_id.sequence: u64`
/// - `16..24`: `worker_id: u64`
/// - `24..32`: `epoch: u64`
/// - `32..40`: `network_id: u64`
/// - `40..48`: `egress_block: u64`
/// - `48..52`: `attempt: u32`
/// - `52..60`: `placed_at_unix_ms: u64` (scheduler wall clock when the record was written)
/// - `60..64`: `reserved: [u8; 4]` (must be zero)
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PlacementRecord {
    pub record_version: u16,
    pub kind: PlacementKind,
    pub job_id: JobId,
    pub worker_id: WorkerId,
    pub epoch: PlacementEpoch,
    pub network_id: u64,
    pub egress_block: u64,
    pub attempt: Attempt,
    /// Scheduler's wall clock (Unix milliseconds) when this record was written.
    pub placed_at_unix_ms: u64,
}

const _: () = assert!(PlacementRecord::WIRE_LEN == 64);

impl PlacementRecord {
    /// Fixed wire size: 64 bytes (one cache line).
    pub const WIRE_LEN: usize = 64;

    /// Construct a new `Assigned` placement record at the current record version.
    #[allow(clippy::too_many_arguments)]
    pub const fn assigned(
        job_id: JobId,
        worker_id: WorkerId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        network_id: u64,
        egress_block: u64,
        placed_at_unix_ms: u64,
    ) -> Self {
        Self {
            record_version: RECORD_VERSION,
            kind: PlacementKind::Assigned,
            job_id,
            worker_id,
            epoch,
            network_id,
            egress_block,
            attempt,
            placed_at_unix_ms,
        }
    }

    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], WireError> {
        if !is_supported_record_version(self.record_version) {
            return Err(WireError::UnsupportedVersion(self.record_version));
        }
        let mut buf = [0u8; Self::WIRE_LEN];
        buf[0..2].copy_from_slice(&self.record_version.to_le_bytes());
        buf[2..4].copy_from_slice(&self.job_id.shard.to_le_bytes());
        buf[4] = self.kind as u8;
        // buf[5..8] reserved zero
        buf[8..16].copy_from_slice(&self.job_id.sequence.to_le_bytes());
        buf[16..24].copy_from_slice(&self.worker_id.to_le_bytes());
        buf[24..32].copy_from_slice(&self.epoch.0.to_le_bytes());
        buf[32..40].copy_from_slice(&self.network_id.to_le_bytes());
        buf[40..48].copy_from_slice(&self.egress_block.to_le_bytes());
        buf[48..52].copy_from_slice(&self.attempt.0.to_le_bytes());
        buf[52..60].copy_from_slice(&self.placed_at_unix_ms.to_le_bytes());
        // buf[60..64] reserved zero
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        if bytes.len() > Self::WIRE_LEN {
            return Err(WireError::TrailingBytes(bytes.len() - Self::WIRE_LEN));
        }
        let record_version = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        if !is_supported_record_version(record_version) {
            return Err(WireError::UnsupportedVersion(record_version));
        }
        if bytes[5..8].iter().any(|&b| b != 0) || bytes[60..64].iter().any(|&b| b != 0) {
            return Err(WireError::NonZeroReserved("placement_record.reserved"));
        }
        let kind = match bytes[4] {
            0 => PlacementKind::Assigned,
            1 => PlacementKind::MoveIntent,
            2 => PlacementKind::MoveAborted,
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "placement_record.kind",
                    value: v as u64,
                });
            }
        };
        let shard = u16::from_le_bytes(bytes[2..4].try_into().unwrap());
        let sequence = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        Ok(Self {
            record_version,
            kind,
            job_id: JobId::new(shard, sequence),
            worker_id: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            epoch: PlacementEpoch(u64::from_le_bytes(bytes[24..32].try_into().unwrap())),
            network_id: u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
            egress_block: u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
            attempt: Attempt(u32::from_le_bytes(bytes[48..52].try_into().unwrap())),
            placed_at_unix_ms: u64::from_le_bytes(bytes[52..60].try_into().unwrap()),
        })
    }
}

/// Reason a job's placement on a worker ended.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum ExitReason {
    /// Guest exited normally (`exit_code` holds the exit status).
    #[default]
    Exited = 0,
    /// Guest terminated by an uncaught signal (`exit_code` holds the signal number).
    Signaled = 1,
    /// The warden stopped with the job's state kept in a snapshot. With a move intent open it
    /// is the source half of a live move (not a terminal exit); without one the log records
    /// it as a stop: the job is exited, holds no worker, and can be resumed or cancelled.
    Moved = 2,
    /// Killed by host/worker fence or grace-period expiration.
    Killed = 3,
    /// Failed during startup or runtime error.
    Failed = 4,
}

/// Fixed 64-byte (1 cache-line) exit record committed to the shard log.
///
/// Deduplicated in the shard log by [`JobId`] and accepted only when
/// `(worker_id, attempt, epoch)` matches the job's current placement.
///
/// Wire layout (little-endian, naturally aligned, zero implicit padding):
/// - `0..2`: `record_version: u16`
/// - `2..4`: `job_id.shard: u16`
/// - `4..5`: `reason: u8` ([`ExitReason`])
/// - `5..8`: `reserved: [u8; 3]` (must be zero)
/// - `8..16`: `job_id.sequence: u64`
/// - `16..24`: `worker_id: u64`
/// - `24..32`: `epoch: u64`
/// - `32..36`: `attempt: u32`
/// - `36..40`: `exit_code: i32`
/// - `40..48`: `exited_at_unix_ms: u64`
/// - `48..56`: `cpu_usec_total: u64` (reserved for usage accounting; nothing fills it yet; `0` = not recorded)
/// - `56..64`: `mem_byte_ms_total: u64` (reserved for usage accounting; nothing fills it yet; `0` = not recorded)
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExitRecord {
    pub record_version: u16,
    pub job_id: JobId,
    pub reason: ExitReason,
    pub worker_id: WorkerId,
    pub epoch: PlacementEpoch,
    pub attempt: Attempt,
    pub exit_code: i32,
    pub exited_at_unix_ms: u64,
    /// Cumulative CPU time consumed in microseconds; reserved for usage accounting, nothing fills
    /// it yet, and `0` means not recorded.
    pub cpu_usec_total: u64,
    /// Cumulative memory-time integral in byte-milliseconds; reserved for usage accounting,
    /// nothing fills it yet, and `0` means not recorded.
    pub mem_byte_ms_total: u64,
}

const _: () = assert!(ExitRecord::WIRE_LEN == 64);

impl ExitRecord {
    /// Fixed wire size: 64 bytes (one cache line).
    pub const WIRE_LEN: usize = 64;

    pub fn encode(&self) -> Result<[u8; Self::WIRE_LEN], WireError> {
        if !is_supported_record_version(self.record_version) {
            return Err(WireError::UnsupportedVersion(self.record_version));
        }
        let mut buf = [0u8; Self::WIRE_LEN];
        buf[0..2].copy_from_slice(&self.record_version.to_le_bytes());
        buf[2..4].copy_from_slice(&self.job_id.shard.to_le_bytes());
        buf[4] = self.reason as u8;
        // buf[5..8] reserved zero
        buf[8..16].copy_from_slice(&self.job_id.sequence.to_le_bytes());
        buf[16..24].copy_from_slice(&self.worker_id.to_le_bytes());
        buf[24..32].copy_from_slice(&self.epoch.0.to_le_bytes());
        buf[32..36].copy_from_slice(&self.attempt.0.to_le_bytes());
        buf[36..40].copy_from_slice(&self.exit_code.to_le_bytes());
        buf[40..48].copy_from_slice(&self.exited_at_unix_ms.to_le_bytes());
        buf[48..56].copy_from_slice(&self.cpu_usec_total.to_le_bytes());
        buf[56..64].copy_from_slice(&self.mem_byte_ms_total.to_le_bytes());
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        if bytes.len() > Self::WIRE_LEN {
            return Err(WireError::TrailingBytes(bytes.len() - Self::WIRE_LEN));
        }
        let record_version = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        if !is_supported_record_version(record_version) {
            return Err(WireError::UnsupportedVersion(record_version));
        }
        if bytes[5..8].iter().any(|&b| b != 0) {
            return Err(WireError::NonZeroReserved("exit_record.reserved"));
        }
        let reason = match bytes[4] {
            0 => ExitReason::Exited,
            1 => ExitReason::Signaled,
            2 => ExitReason::Moved,
            3 => ExitReason::Killed,
            4 => ExitReason::Failed,
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "exit_record.reason",
                    value: v as u64,
                });
            }
        };
        let shard = u16::from_le_bytes(bytes[2..4].try_into().unwrap());
        let sequence = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        Ok(Self {
            record_version,
            job_id: JobId::new(shard, sequence),
            reason,
            worker_id: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            epoch: PlacementEpoch(u64::from_le_bytes(bytes[24..32].try_into().unwrap())),
            attempt: Attempt(u32::from_le_bytes(bytes[32..36].try_into().unwrap())),
            exit_code: i32::from_le_bytes(bytes[36..40].try_into().unwrap()),
            exited_at_unix_ms: u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
            cpu_usec_total: u64::from_le_bytes(bytes[48..56].try_into().unwrap()),
            mem_byte_ms_total: u64::from_le_bytes(bytes[56..64].try_into().unwrap()),
        })
    }
}
