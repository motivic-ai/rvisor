//! Single-node shard request log state machine (`ShardLog`).
//!
//! Stores fixed-layout, versioned `rvisor-protocol` create, placement, and exit records,
//! assigns globally unique 80-bit [`JobId`]s from a shard-local monotonic counter,
//! maintains deadline-bounded `RequestId` idempotency across compaction, enforces
//! `LeaderTerm` fencing, tracks two-phase move epochs, and provides O(1) live placement
//! lookups.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, CreateMode, Digest, ExitReason, ExitRecord, HashAlgorithm,
    JobCreateRequest, JobId, JobKind, LeaderTerm, PlacementEpoch, PlacementKind, PlacementRecord,
    RECORD_VERSION, RequestId, ShardId, TenantId, WireError, WorkerId, is_supported_record_version,
};

use crate::error::{ExitResultError, LogError};
use crate::util::{FastBuildHasher, crc32, stable_route_hash};
use crate::wal::{
    SNAPSHOT_FORMAT_VERSION, SNAPSHOT_MAGIC, SyncMode, WalPayload, WalRecord, WalStorage,
};

const DEFAULT_WAL_BUFFER_BYTES: usize = 64 * 1024;
const SNAPSHOT_HEADER_LEN: usize = 24;

/// State-machine version of a shard request log.
///
/// - [`SHARD_SM_VERSION_V1`] (1): pre-#355 baseline. `ExitReason::Moved` is always non-terminal
///   ([`ExitOutcome::NonTerminalMoved`], job stays live) and `record_manifest_owner` is refused.
/// - [`SHARD_SM_VERSION_V2`] (2): `ExitReason::Moved` without an open move intent records a stop
///   (`JobState::Exited`, resumable) and `record_manifest_owner` is enabled.
pub type ShardStateMachineVersion = u16;

/// Pre-#355 baseline state-machine version (no stop-without-move-intent, no manifest-owner).
pub const SHARD_SM_VERSION_V1: ShardStateMachineVersion = 1;

/// State-machine version enabling stop exits (`ExitReason::Moved` without move intent) and
/// `RecordManifestOwner`.
pub const SHARD_SM_VERSION_V2: ShardStateMachineVersion = 2;

/// Highest shard state-machine version supported by this build.
pub const CURRENT_SHARD_SM_VERSION: ShardStateMachineVersion = SHARD_SM_VERSION_V2;

/// Advertised state-machine version capabilities of a shard log replica or Raft group.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShardCapabilities {
    /// Highest state-machine version supported by this replica's binary.
    pub supported_version: ShardStateMachineVersion,
    /// The state-machine version this replica runs at.
    pub effective_version: ShardStateMachineVersion,
}

impl ShardCapabilities {
    /// Fail-closed v1 baseline capabilities assumed for older or unresponsive peers.
    pub const V1: Self = Self {
        supported_version: SHARD_SM_VERSION_V1,
        effective_version: SHARD_SM_VERSION_V1,
    };
}
const MIN_DEDUP_ENTRY_LEN: usize = 16 + JobId::WIRE_LEN + 8;
const MIN_JOB_ENTRY_LEN: usize = JobId::WIRE_LEN + 1 + 1 + 6 * 8 + JobCreateRequest::WIRE_LEN;
const MANIFEST_OWNER_LEN: usize = 8 + 32;
const SNAPSHOT_MANIFEST_BLOB_TAG: BlobTag =
    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index);

fn validate_exit_result_blob(result: Option<BlobId>) -> Result<(), WireError> {
    if let Some(blob) = result {
        if blob.is_zero() {
            return Err(WireError::InvalidField("exit.result must be non-zero"));
        }
        blob.tag.algorithm()?;
        if blob.tag != SNAPSHOT_MANIFEST_BLOB_TAG {
            return Err(WireError::InvalidField(
                "exit.result must be a sha256 index blob",
            ));
        }
        if blob.digest == [0u8; 32] {
            return Err(WireError::InvalidField(
                "exit.result digest must be non-zero",
            ));
        }
    }
    Ok(())
}

/// Check whether [`ShardLog::append_exit_with_result`] accepts `result` for a job of `kind`
/// exiting with `reason`.
///
/// Covers every result-based refusal the log's exit path can make: zero id, reserved bits in the
/// tag, unknown hash algorithm, a tag that is not a SHA-256 index blob, a zero digest, and a
/// result attached to a non-`ImageBuild` exit whose reason is not [`ExitReason::Moved`].
pub fn validate_exit_result_for(
    kind: JobKind,
    reason: ExitReason,
    result: Option<BlobId>,
) -> Result<(), ExitResultError> {
    validate_exit_result_blob(result).map_err(ExitResultError::Wire)?;
    if kind != JobKind::ImageBuild && reason != ExitReason::Moved && result.is_some() {
        return Err(ExitResultError::Unexpected { kind, reason });
    }
    Ok(())
}
const JOB_SLAB_SHIFT: usize = 12;
const JOB_SLAB_CHUNK_LEN: usize = 1 << JOB_SLAB_SHIFT; // 4,096 entries per chunk
const JOB_SLAB_MASK: usize = JOB_SLAB_CHUNK_LEN - 1;
/// Maximum dense sequence stored in the chunked slab (`~64M` jobs/shard); any sparse
/// snapshot sequence above this falls back transparently to a keyed `HashMap`.
const MAX_DENSE_JOB_SEQ: u64 = 64 * 1024 * 1024;

/// Chunked O(1) dense job table keyed by 1-based `job_id.sequence`, with a sparse
/// `HashMap` fallback for arbitrary non-dense snapshot sequences.
///
/// Eliminates multi-hundred-megabyte `HashMap<u64, JobEntry>` rehashing pauses on
/// high-throughput replicated shards because fixed 4,096-entry chunks never move
/// or rehash previously inserted `JobEntry`s.
struct JobTable {
    chunks: Vec<Vec<Option<JobEntry>>>,
    sparse: HashMap<u64, JobEntry, FastBuildHasher>,
    len: usize,
}

impl JobTable {
    fn new() -> Self {
        Self {
            chunks: Vec::new(),
            sparse: HashMap::with_hasher(FastBuildHasher::new()),
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn dense_coords(seq: u64) -> Option<(usize, usize)> {
        if seq == 0 || seq > MAX_DENSE_JOB_SEQ {
            return None;
        }
        let idx = (seq - 1) as usize;
        Some((idx >> JOB_SLAB_SHIFT, idx & JOB_SLAB_MASK))
    }

    #[inline]
    fn get(&self, seq: &u64) -> Option<&JobEntry> {
        if let Some((ci, slot)) = Self::dense_coords(*seq)
            && let Some(chunk) = self.chunks.get(ci)
            && let Some(entry) = chunk.get(slot).and_then(Option::as_ref)
        {
            return Some(entry);
        }
        if self.sparse.is_empty() {
            return None;
        }
        self.sparse.get(seq)
    }

    #[inline]
    fn get_mut(&mut self, seq: &u64) -> Option<&mut JobEntry> {
        if let Some((ci, slot)) = Self::dense_coords(*seq)
            && let Some(chunk) = self.chunks.get_mut(ci)
            && let Some(slot_ref) = chunk.get_mut(slot)
            && slot_ref.is_some()
        {
            return slot_ref.as_mut();
        }
        if self.sparse.is_empty() {
            return None;
        }
        self.sparse.get_mut(seq)
    }

    #[inline]
    fn contains_key(&self, seq: &u64) -> bool {
        self.get(seq).is_some()
    }

    #[inline]
    fn insert(&mut self, seq: u64, entry: JobEntry) {
        if let Some((ci, slot)) = Self::dense_coords(seq)
            && ci <= self.chunks.len()
        {
            if ci == self.chunks.len() {
                let mut chunk = Vec::with_capacity(JOB_SLAB_CHUNK_LEN);
                chunk.resize_with(JOB_SLAB_CHUNK_LEN, || None);
                self.chunks.push(chunk);
            }
            if self.chunks[ci][slot].replace(entry).is_none()
                && (self.sparse.is_empty() || self.sparse.remove(&seq).is_none())
            {
                self.len += 1;
            }
            return;
        }
        if self.sparse.insert(seq, entry).is_none() {
            self.len += 1;
        }
    }

    fn values(&self) -> impl Iterator<Item = &JobEntry> {
        self.chunks
            .iter()
            .flat_map(|c| c.iter().filter_map(Option::as_ref))
            .chain(self.sparse.values())
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut JobEntry> {
        self.chunks
            .iter_mut()
            .flat_map(|c| c.iter_mut().filter_map(Option::as_mut))
            .chain(self.sparse.values_mut())
    }
}

/// Lifecycle state of a job tracked by the shard log and control-plane RPC.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum JobState {
    /// Create or resume logged; awaiting placement onto a worker.
    #[default]
    Pending = 0,
    /// Placement committed in the shard log; spawn in flight or starting on worker.
    Placed = 1,
    /// Worker reported ready / interactive (runtime state surfaced via control RPC).
    Running = 2,
    /// Terminal exit recorded in the shard log.
    Exited = 3,
}

impl JobState {
    /// Returns `true` if the job has not terminally exited.
    pub const fn is_live(self) -> bool {
        !matches!(self, Self::Exited)
    }

    /// Lowercase status label for API responses and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Placed => "placed",
            Self::Running => "running",
            Self::Exited => "exited",
        }
    }

    /// Decode from a 1-byte wire discriminant.
    pub const fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(Self::Pending),
            1 => Ok(Self::Placed),
            2 => Ok(Self::Running),
            3 => Ok(Self::Exited),
            other => Err(WireError::InvalidDiscriminant {
                field: "job_state",
                value: other as u64,
            }),
        }
    }
}

/// Configuration for constructing or opening a [`ShardLog`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShardLogConfig {
    pub shard_id: ShardId,
    pub initial_leader_term: LeaderTerm,
    /// Optional state directory for WAL + snapshot persistence (`None` = in-memory only).
    pub state_dir: Option<PathBuf>,
    pub sync_mode: SyncMode,
    /// Userspace buffer threshold in bytes when `sync_mode == SyncMode::Buffered`.
    pub wal_buffer_bytes: usize,
    /// Effective state-machine version governing v2+ features (defaults to
    /// [`CURRENT_SHARD_SM_VERSION`]).
    pub state_machine_version: ShardStateMachineVersion,
}

impl ShardLogConfig {
    /// Create an in-memory configuration.
    pub fn in_memory(shard_id: ShardId, initial_leader_term: LeaderTerm) -> Self {
        Self {
            shard_id,
            initial_leader_term,
            state_dir: None,
            sync_mode: SyncMode::Always,
            wal_buffer_bytes: DEFAULT_WAL_BUFFER_BYTES,
            state_machine_version: CURRENT_SHARD_SM_VERSION,
        }
    }

    /// Create a durable file-backed configuration using [`SyncMode::Always`].
    pub fn persistent(
        state_dir: impl Into<PathBuf>,
        shard_id: ShardId,
        initial_leader_term: LeaderTerm,
    ) -> Self {
        Self {
            shard_id,
            initial_leader_term,
            state_dir: Some(state_dir.into()),
            sync_mode: SyncMode::Always,
            wal_buffer_bytes: DEFAULT_WAL_BUFFER_BYTES,
            state_machine_version: CURRENT_SHARD_SM_VERSION,
        }
    }
}

/// Entry in the deadline-bounded `RequestId -> (JobId, deadline_unix_ms)` dedup table.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DedupEntry {
    pub job_id: JobId,
    pub deadline_unix_ms: u64,
}

/// Materialized per-job state maintained by [`ShardLog`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobEntry {
    pub job_id: JobId,
    /// Most recent create or resume request committed for this job.
    pub create_request: JobCreateRequest,
    pub state: JobState,
    /// Authoritative current placement (always `PlacementKind::Assigned` while live and placed).
    pub current_placement: Option<PlacementRecord>,
    /// Open two-phase move intent reserving `epoch` on a target worker without altering
    /// `current_placement`.
    pub open_move_intent: Option<PlacementRecord>,
    /// Next unallocated [`PlacementEpoch`] for this job (starts at `1`, never reused).
    pub next_epoch: PlacementEpoch,
    /// Terminal exit record for the current incarnation (`None` while live).
    pub last_exit: Option<ExitRecord>,
    /// Number of terminal exits recorded for the current incarnation (`0` while live, `1` once
    /// exited, never exceeds `1`).
    pub exit_count: u64,
    /// Cumulative terminal exits recorded across all incarnations (resumes).
    pub total_exits: u64,
    /// Incarnation counter (`1` on initial create, incremented on each accepted resume).
    pub incarnation: u64,
    pub created_log_index: u64,
    pub updated_log_index: u64,
    /// Most recent committed snapshot manifest recorded for this job via
    /// [`ShardLog::record_manifest_owner`], cleared if ownership is removed via
    /// [`ShardLog::remove_manifest_owner`].
    pub last_snapshot: Option<Digest>,
    /// Incarnation that recorded `last_snapshot` (`0` when `last_snapshot` is `None`).
    pub last_snapshot_incarnation: u64,
    /// Result blob recorded with the current incarnation's exit via
    /// [`ShardLog::append_exit_with_result`], cleared when a resume starts a new incarnation.
    pub result: Option<BlobId>,
}

/// Outcome of [`ShardLog::append_create`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CreateOutcome {
    pub job_id: JobId,
    /// `true` if this was an idempotent retry of an existing unexpired `RequestId`.
    pub deduplicated: bool,
    pub log_index: u64,
}

/// Outcome of [`ShardLog::append_placement`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PlacementOutcome {
    pub record: PlacementRecord,
    pub next_epoch: PlacementEpoch,
    pub log_index: u64,
}

/// Outcome of [`ShardLog::append_exit`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ExitOutcome {
    /// Terminal exit recorded for the first time (`exit_count == 1`).
    Recorded {
        record: ExitRecord,
        exit_count: u64,
        log_index: u64,
    },
    /// Idempotent duplicate of the already-recorded terminal exit (`exit_count` unchanged at `1`).
    Deduplicated { record: ExitRecord, exit_count: u64 },
    /// Non-terminal [`ExitReason::Moved`] accepted for current placement; job stays live.
    NonTerminalMoved { record: ExitRecord },
}

/// Active manifest/spec/result blob roots for a job (consumed by `rvisor-infra-registry` GC mark).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LiveJobRoot {
    pub job_id: JobId,
    pub manifest_blob: Option<rvisor_protocol::BlobId>,
    pub spec_blob: Option<rvisor_protocol::BlobId>,
    pub result_blob: Option<rvisor_protocol::BlobId>,
}

/// Summary returned by [`ShardLog::compact`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CompactionStats {
    pub pruned_dedup_entries: usize,
    pub retained_dedup_entries: usize,
    pub job_count: usize,
    pub snapshot_log_index: u64,
}

/// Deterministically route a create or resume request to a shard in `0..shard_count`.
///
/// `CreateMode::Resume` always routes to `request.job_id.shard`.
/// `CreateMode::Create` hashes `(tenant_id, request_id)` uniformly into `0..shard_count`.
///
/// # Panics
/// Panics if `shard_count == 0` for `CreateMode::Create`.
pub fn route_shard(request: &JobCreateRequest, shard_count: u16) -> ShardId {
    match request.flags.mode() {
        CreateMode::Resume => request.job_id.shard,
        CreateMode::Create => {
            assert!(shard_count > 0, "shard_count must be > 0");
            (stable_route_hash(request.tenant_id, &request.request_id) % u64::from(shard_count))
                as ShardId
        }
    }
}

/// Single-node shard request log state machine with optional durable WAL + snapshot compaction.
pub struct ShardLog {
    shard_id: ShardId,
    leader_term: LeaderTerm,
    next_sequence: u64,
    log_index: u64,
    dedup: HashMap<RequestId, DedupEntry, FastBuildHasher>,
    /// Dedicated compact O(1) live placement lookup table keyed by shard-local `sequence`.
    /// Invariant: contains an entry iff `jobs[seq].current_placement` is `Some`.
    placements: HashMap<u64, PlacementRecord, FastBuildHasher>,
    /// Sequences with an open `MoveIntent` so `advance_leader_term` runs in O(open moves).
    open_move_sequences: Vec<u64>,
    jobs: JobTable,
    /// `(tenant, manifest)` for every snapshot manifest committed for one of the tenant's jobs.
    manifest_owners: BTreeSet<(TenantId, Digest)>,
    state_machine_version: ShardStateMachineVersion,
    wal: Option<WalStorage>,
}

impl ShardLog {
    /// Create a fresh in-memory shard log with no disk backing.
    pub fn in_memory(shard_id: ShardId, initial_leader_term: LeaderTerm) -> Self {
        Self::in_memory_with_version(shard_id, initial_leader_term, CURRENT_SHARD_SM_VERSION)
    }

    /// Create a fresh in-memory shard log pinned to an explicit state-machine version.
    pub fn in_memory_with_version(
        shard_id: ShardId,
        initial_leader_term: LeaderTerm,
        state_machine_version: ShardStateMachineVersion,
    ) -> Self {
        Self {
            shard_id,
            leader_term: initial_leader_term,
            next_sequence: 1,
            log_index: 0,
            dedup: HashMap::with_hasher(FastBuildHasher::new()),
            placements: HashMap::with_hasher(FastBuildHasher::new()),
            open_move_sequences: Vec::new(),
            jobs: JobTable::new(),
            manifest_owners: BTreeSet::new(),
            state_machine_version: state_machine_version
                .clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION),
            wal: None,
        }
    }

    /// Open (or create) a durable file-backed shard log in `state_dir` using [`SyncMode::Always`].
    ///
    /// Replays any existing snapshot and WAL on recovery.
    pub fn open(
        state_dir: impl Into<PathBuf>,
        shard_id: ShardId,
        initial_leader_term: LeaderTerm,
    ) -> Result<Self, LogError> {
        Self::open_with_config(ShardLogConfig::persistent(
            state_dir,
            shard_id,
            initial_leader_term,
        ))
    }

    /// Open (or create) a shard log from a full [`ShardLogConfig`].
    pub fn open_with_config(config: ShardLogConfig) -> Result<Self, LogError> {
        let clamped_version = config
            .state_machine_version
            .clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
        let Some(dir) = config.state_dir else {
            return Ok(Self::in_memory_with_version(
                config.shard_id,
                config.initial_leader_term,
                clamped_version,
            ));
        };

        let loaded = WalStorage::open_and_load(
            dir,
            config.shard_id,
            config.initial_leader_term,
            config.sync_mode,
            config.wal_buffer_bytes,
        )?;

        let mut log = match loaded.snapshot_bytes {
            Some(bytes) => {
                let mut recovered = Self::from_snapshot(&bytes)?;
                if recovered.shard_id != config.shard_id {
                    return Err(LogError::WrongShard {
                        expected: config.shard_id,
                        got: recovered.shard_id,
                    });
                }
                recovered.state_machine_version = clamped_version;
                recovered
            }
            None => Self::in_memory_with_version(
                config.shard_id,
                loaded.wal_initial_term,
                clamped_version,
            ),
        };

        let snapshot_index = log.log_index;
        let mut last_seen_wal_index: Option<u64> = None;
        for record in loaded.wal_records {
            if record.log_index == 0 {
                return Err(LogError::Corruption(
                    "WAL record has invalid log_index 0".into(),
                ));
            }
            if let Some(prev) = last_seen_wal_index
                && record.log_index <= prev
            {
                return Err(LogError::Corruption(format!(
                    "non-monotonic WAL log_index: {} after {}",
                    record.log_index, prev
                )));
            }
            last_seen_wal_index = Some(record.log_index);

            if log.log_index == snapshot_index && record.log_index <= snapshot_index {
                // Already folded into the snapshot (crash between snapshot rename and WAL rotate).
                continue;
            }
            let expected = log
                .log_index
                .checked_add(1)
                .ok_or_else(|| LogError::Corruption("WAL log_index overflow".into()))?;
            if record.log_index != expected {
                return Err(LogError::Corruption(format!(
                    "non-contiguous WAL log_index: expected {expected}, got {}",
                    record.log_index
                )));
            }
            log.replay_wal_record(record)?;
        }

        log.wal = Some(loaded.storage);
        Ok(log)
    }

    /// Return the shard identifier owned by this log.
    #[inline]
    pub fn shard_id(&self) -> ShardId {
        self.shard_id
    }

    /// Return the shard's current [`LeaderTerm`].
    #[inline]
    pub fn leader_term(&self) -> LeaderTerm {
        self.leader_term
    }

    /// Return the effective state-machine version governing this shard log.
    #[inline]
    pub fn state_machine_version(&self) -> ShardStateMachineVersion {
        self.state_machine_version
    }

    /// Update the effective state-machine version (clamped to `[SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION]`).
    #[inline]
    pub fn set_state_machine_version(&mut self, version: ShardStateMachineVersion) {
        self.state_machine_version = version.clamp(SHARD_SM_VERSION_V1, CURRENT_SHARD_SM_VERSION);
    }

    /// Return this shard log's supported and effective state-machine capabilities.
    #[inline]
    pub fn capabilities(&self) -> ShardCapabilities {
        ShardCapabilities {
            supported_version: CURRENT_SHARD_SM_VERSION,
            effective_version: self.state_machine_version,
        }
    }

    /// Return the current committed log index (0 before any mutations).
    #[inline]
    pub fn log_index(&self) -> u64 {
        self.log_index
    }

    /// Return the next shard-local job sequence that will be assigned on create.
    #[inline]
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// O(1) lookup of a job's current live [`PlacementRecord`].
    ///
    /// Returns `None` if the job belongs to a different shard, is unknown,
    /// has not yet been placed, or has terminally exited.
    #[inline]
    pub fn placement(&self, job_id: JobId) -> Option<PlacementRecord> {
        if job_id.shard != self.shard_id {
            return None;
        }
        self.placements.get(&job_id.sequence).copied()
    }

    /// Return the currently open [`PlacementKind::MoveIntent`] for `job_id`, if any.
    #[inline]
    pub fn open_move_intent(&self, job_id: JobId) -> Option<PlacementRecord> {
        self.job(job_id).and_then(|e| e.open_move_intent)
    }

    /// Return the next unallocated [`PlacementEpoch`] for `job_id`.
    #[inline]
    pub fn next_placement_epoch(&self, job_id: JobId) -> Option<PlacementEpoch> {
        self.job(job_id).map(|e| e.next_epoch)
    }

    /// Look up full materialized state for `job_id`.
    #[inline]
    pub fn job(&self, job_id: JobId) -> Option<&JobEntry> {
        if job_id.shard != self.shard_id {
            return None;
        }
        self.jobs.get(&job_id.sequence)
    }

    /// Look up a `RequestId` in the active idempotency map.
    #[inline]
    pub fn lookup_request(&self, request_id: &RequestId) -> Option<DedupEntry> {
        self.dedup.get(request_id).copied()
    }

    /// Number of entries currently stored in the `RequestId` idempotency map.
    #[inline]
    pub fn dedup_len(&self) -> usize {
        self.dedup.len()
    }

    /// Total number of jobs tracked in this shard (live and exited).
    #[inline]
    pub fn job_count(&self) -> usize {
        self.jobs.len()
    }

    /// Number of jobs with an active live placement.
    #[inline]
    pub fn live_placement_count(&self) -> usize {
        self.placements.len()
    }

    /// Iterate over all jobs tracked in this shard.
    pub fn jobs(&self) -> impl Iterator<Item = &JobEntry> {
        self.jobs.values()
    }

    /// Iterate over all active live [`PlacementRecord`]s.
    pub fn live_placements(&self) -> impl Iterator<Item = &PlacementRecord> {
        self.placements.values()
    }

    /// Return manifest and spec blob roots for every live job, every stopped job
    /// (`JobState::Exited` with [`ExitReason::Moved`]) carrying a `last_snapshot`,
    /// and every owner-recorded snapshot manifest in this shard.
    ///
    /// Consumed by `rvisor-infra-registry` at garbage-collection mark time so
    /// live jobs, stopped jobs, and tenant-owned snapshot manifests remain GC roots
    /// without per-job registry writes.
    pub fn live_job_roots(&self) -> Vec<LiveJobRoot> {
        let mut roots = Vec::new();
        let mut emitted_manifests: HashSet<BlobId, FastBuildHasher> =
            HashSet::with_hasher(FastBuildHasher::new());

        for entry in self.jobs.values() {
            let result_blob = entry.result.filter(|id| !id.is_zero());
            if entry.state.is_live() {
                let tag = entry.create_request.blob_tag;
                let manifest_blob = if entry.create_request.manifest_digest != [0u8; 32] {
                    let mb = BlobId::new(tag, entry.create_request.manifest_digest);
                    emitted_manifests.insert(mb);
                    Some(mb)
                } else {
                    None
                };
                let spec_blob = if entry.create_request.spec_digest != [0u8; 32] {
                    Some(BlobId::new(tag, entry.create_request.spec_digest))
                } else {
                    None
                };
                roots.push(LiveJobRoot {
                    job_id: entry.job_id,
                    manifest_blob,
                    spec_blob,
                    result_blob,
                });
            } else if entry.state == JobState::Exited
                && entry
                    .last_exit
                    .is_some_and(|e| e.reason == ExitReason::Moved)
                && let Some(digest) = entry.last_snapshot
                && digest != [0u8; 32]
            {
                let mb = BlobId::new(entry.create_request.blob_tag, digest);
                emitted_manifests.insert(mb);
                roots.push(LiveJobRoot {
                    job_id: entry.job_id,
                    manifest_blob: Some(mb),
                    spec_blob: None,
                    result_blob,
                });
            } else if let Some(rb) = result_blob {
                roots.push(LiveJobRoot {
                    job_id: entry.job_id,
                    manifest_blob: None,
                    spec_blob: None,
                    result_blob: Some(rb),
                });
            }
        }

        if !self.manifest_owners.is_empty() {
            let mut extra_manifests = BTreeSet::new();
            for &(_tenant_id, manifest) in &self.manifest_owners {
                if manifest != [0u8; 32] {
                    let mb = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, manifest);
                    if !emitted_manifests.contains(&mb) {
                        extra_manifests.insert(mb);
                    }
                }
            }
            let sentinel = JobId::new(self.shard_id, 0);
            for mb in extra_manifests {
                roots.push(LiveJobRoot {
                    job_id: sentinel,
                    manifest_blob: Some(mb),
                    spec_blob: None,
                    result_blob: None,
                });
            }
        }

        roots
    }

    /// Whether `manifest` is recorded as a snapshot of one of `tenant_id`'s jobs.
    pub fn manifest_owned(&self, tenant_id: TenantId, manifest: &Digest) -> bool {
        self.manifest_owners.contains(&(tenant_id, *manifest))
    }

    /// Whether any v2 manifest-owner entries are present in this shard log.
    pub fn has_manifest_owners(&self) -> bool {
        !self.manifest_owners.is_empty()
    }

    pub(crate) fn take_wal(&mut self) -> Option<WalStorage> {
        self.wal.take()
    }

    pub(crate) fn prepare_record_manifest_owner(
        &self,
        leader_term: LeaderTerm,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<Option<WalRecord>, LogError> {
        if self.state_machine_version < SHARD_SM_VERSION_V2 {
            return Err(LogError::UnsupportedCapability {
                feature: "record_manifest_owner",
                required: SHARD_SM_VERSION_V2,
                effective: self.state_machine_version,
            });
        }
        self.check_leader_term(leader_term)?;
        if job_id.shard != self.shard_id {
            return Err(LogError::WrongShard {
                expected: self.shard_id,
                got: job_id.shard,
            });
        }
        if manifest == [0u8; 32] {
            return Err(LogError::Wire(WireError::InvalidField(
                "manifest_owner.manifest must be non-zero",
            )));
        }
        let entry = self
            .jobs
            .get(&job_id.sequence)
            .ok_or(LogError::JobNotFound(job_id))?;
        let tenant_id = entry.create_request.tenant_id;
        let already_owned = self.manifest_owners.contains(&(tenant_id, manifest));
        let updates_last_snapshot = entry.state != JobState::Exited
            && entry.incarnation == capture_incarnation
            && !(entry.last_snapshot == Some(manifest)
                && entry.last_snapshot_incarnation == entry.incarnation);
        if already_owned && !updates_last_snapshot {
            return Ok(None);
        }
        let next_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;
        Ok(Some(WalRecord {
            log_index: next_index,
            payload: WalPayload::ManifestOwner {
                tenant_id,
                manifest,
                job_id,
                capture_incarnation,
            },
        }))
    }

    pub(crate) fn apply_record_manifest_owner_committed(
        &mut self,
        log_index: u64,
        tenant_id: TenantId,
        manifest: Digest,
        job_id: JobId,
        capture_incarnation: u64,
    ) {
        self.log_index = log_index;
        self.manifest_owners.insert((tenant_id, manifest));
        if let Some(entry) = self.jobs.get_mut(&job_id.sequence)
            && entry.state != JobState::Exited
            && entry.incarnation == capture_incarnation
        {
            entry.last_snapshot = Some(manifest);
            entry.last_snapshot_incarnation = entry.incarnation;
        }
    }

    /// Append only to establish tenant ownership or update the snapshot of the still-live
    /// `capture_incarnation`, returning `false` when neither changes.
    pub fn record_manifest_owner(
        &mut self,
        leader_term: LeaderTerm,
        job_id: JobId,
        manifest: Digest,
        capture_incarnation: u64,
    ) -> Result<bool, LogError> {
        let Some(rec) =
            self.prepare_record_manifest_owner(leader_term, job_id, manifest, capture_incarnation)?
        else {
            return Ok(false);
        };
        if let Some(wal) = &mut self.wal {
            wal.append(&rec)?;
        }
        if let WalPayload::ManifestOwner {
            tenant_id,
            manifest,
            job_id,
            capture_incarnation,
        } = rec.payload
        {
            self.apply_record_manifest_owner_committed(
                rec.log_index,
                tenant_id,
                manifest,
                job_id,
                capture_incarnation,
            );
        }
        Ok(true)
    }

    pub(crate) fn prepare_remove_manifest_owner(
        &self,
        leader_term: LeaderTerm,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<Option<WalRecord>, LogError> {
        if self.state_machine_version < SHARD_SM_VERSION_V2 {
            return Err(LogError::UnsupportedCapability {
                feature: "remove_manifest_owner",
                required: SHARD_SM_VERSION_V2,
                effective: self.state_machine_version,
            });
        }
        self.check_leader_term(leader_term)?;
        if manifest == [0u8; 32] {
            return Err(LogError::Wire(WireError::InvalidField(
                "remove_manifest_owner.manifest must be non-zero",
            )));
        }
        let has_owner = self.manifest_owners.contains(&(tenant_id, manifest));
        let has_job_snap = self.jobs.values().any(|entry| {
            entry.create_request.tenant_id == tenant_id && entry.last_snapshot == Some(manifest)
        });
        if !has_owner && !has_job_snap {
            return Ok(None);
        }
        let next_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;
        Ok(Some(WalRecord {
            log_index: next_index,
            payload: WalPayload::RemoveManifestOwner {
                tenant_id,
                manifest,
            },
        }))
    }

    /// Remove `(tenant_id, manifest)` from `manifest_owners` and clear `last_snapshot` on any
    /// job belonging to `tenant_id` whose `last_snapshot == Some(manifest)`.
    ///
    /// Returns `Ok(false)` without writing WAL when neither ownership nor any matching
    /// `last_snapshot` exists (idempotent).
    pub fn remove_manifest_owner(
        &mut self,
        leader_term: LeaderTerm,
        tenant_id: TenantId,
        manifest: Digest,
    ) -> Result<bool, LogError> {
        let Some(rec) = self.prepare_remove_manifest_owner(leader_term, tenant_id, manifest)?
        else {
            return Ok(false);
        };
        if let Some(wal) = &mut self.wal {
            wal.append(&rec)?;
        }
        self.log_index = rec.log_index;
        self.apply_remove_manifest_owner_committed(tenant_id, manifest);
        Ok(true)
    }

    pub(crate) fn apply_remove_manifest_owner_committed(
        &mut self,
        tenant_id: TenantId,
        manifest: Digest,
    ) {
        self.manifest_owners.remove(&(tenant_id, manifest));
        for entry in self.jobs.values_mut() {
            if entry.create_request.tenant_id == tenant_id && entry.last_snapshot == Some(manifest)
            {
                entry.last_snapshot = None;
                entry.last_snapshot_incarnation = 0;
            }
        }
    }

    pub(crate) fn prepare_term_advance(&self, new_term: LeaderTerm) -> Result<WalRecord, LogError> {
        if new_term <= self.leader_term {
            return Err(LogError::StaleLeaderTerm {
                current: self.leader_term,
                got: new_term,
            });
        }
        let next_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;
        Ok(WalRecord {
            log_index: next_index,
            payload: WalPayload::TermAdvance(new_term),
        })
    }

    /// Advance the shard's [`LeaderTerm`] to a strictly higher term.
    ///
    /// Per migration fencing rules, leader takeover automatically aborts every
    /// open [`PlacementKind::MoveIntent`] without modifying any source placement
    /// and without reusing any taken epoch. Returns the synthetic `MoveAborted`
    /// records (sorted by `JobId`).
    pub fn advance_leader_term(
        &mut self,
        new_term: LeaderTerm,
    ) -> Result<Vec<PlacementRecord>, LogError> {
        let rec = self.prepare_term_advance(new_term)?;
        if let Some(wal) = &mut self.wal {
            wal.append(&rec)?;
        }
        let aborted = self.apply_term_advance_committed(rec.log_index, new_term);
        Ok(aborted)
    }

    /// Reserve hash table capacity ahead of applying a replicated create batch.
    #[inline]
    pub(crate) fn reserve_for_creates(&mut self, additional: usize) {
        self.dedup.reserve(additional);
    }

    /// Fast-path create apply for an already wire-validated [`JobCreateRequest`] inside an
    /// in-memory replicated `ShardLog` (avoids duplicate validation and double dedup hashing).
    #[inline]
    pub(crate) fn append_validated_create_in_memory(
        &mut self,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<CreateOutcome, LogError> {
        debug_assert!(self.wal.is_none());
        use std::collections::hash_map::Entry;
        match self.dedup.entry(request.request_id) {
            Entry::Occupied(occ) => {
                let existing = *occ.get();
                if now_unix_ms > existing.deadline_unix_ms || now_unix_ms > request.deadline_unix_ms
                {
                    return Err(LogError::RequestExpired {
                        request_id: request.request_id,
                        deadline_unix_ms: existing.deadline_unix_ms.min(request.deadline_unix_ms),
                        now_unix_ms,
                    });
                }
                if request.flags.mode() == CreateMode::Resume && existing.job_id != request.job_id {
                    return Err(LogError::RequestIdConflict {
                        request_id: request.request_id,
                        existing_job_id: existing.job_id,
                        requested_job_id: request.job_id,
                    });
                }
                Ok(CreateOutcome {
                    job_id: existing.job_id,
                    deduplicated: true,
                    log_index: self.log_index,
                })
            }
            Entry::Vacant(vac) => {
                if now_unix_ms > request.deadline_unix_ms {
                    return Err(LogError::RequestExpired {
                        request_id: request.request_id,
                        deadline_unix_ms: request.deadline_unix_ms,
                        now_unix_ms,
                    });
                }
                match request.flags.mode() {
                    CreateMode::Create => {
                        check_claims_manifest(self.state_machine_version, &request)?;
                        let seq = self.next_sequence;
                        let assigned_job_id = assign_job_id(self.shard_id, seq)?;
                        let next_index = self
                            .log_index
                            .checked_add(1)
                            .ok_or(LogError::CounterOverflow("log_index"))?;
                        vac.insert(DedupEntry {
                            job_id: assigned_job_id,
                            deadline_unix_ms: request.deadline_unix_ms,
                        });
                        self.log_index = next_index;
                        self.next_sequence = seq + 1;
                        self.jobs.insert(
                            seq,
                            JobEntry {
                                job_id: assigned_job_id,
                                create_request: request,
                                state: JobState::Pending,
                                current_placement: None,
                                open_move_intent: None,
                                next_epoch: PlacementEpoch(1),
                                last_exit: None,
                                exit_count: 0,
                                total_exits: 0,
                                incarnation: 1,
                                created_log_index: next_index,
                                updated_log_index: next_index,
                                last_snapshot: None,
                                last_snapshot_incarnation: 0,
                                result: None,
                            },
                        );
                        self.claim_manifest(&request);
                        Ok(CreateOutcome {
                            job_id: assigned_job_id,
                            deduplicated: false,
                            log_index: next_index,
                        })
                    }
                    CreateMode::Resume => {
                        self.append_create(self.leader_term, request, now_unix_ms)
                    }
                }
            }
        }
    }

    /// Append a [`JobCreateRequest`] (`CreateMode::Create` or `CreateMode::Resume`).
    ///
    /// - Enforces `leader_term` fencing.
    /// - Deduplicates retries of the same `RequestId` when `now_unix_ms <= deadline_unix_ms`.
    /// - Refuses requests (including retries) when `now_unix_ms > deadline_unix_ms`.
    /// - For `CreateMode::Create`, allocates a monotonic shard-local `JobId { shard, sequence }`
    ///   independent of `log_index`.
    /// - For `CreateMode::Resume`, rejects shard mismatches, already-live jobs and jobs whose
    ///   last exit is not a stop, and re-activates a stopped job while preserving `JobId` and
    ///   `next_epoch`.
    pub fn append_create(
        &mut self,
        leader_term: LeaderTerm,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<CreateOutcome, LogError> {
        let validated = validate_create_against(
            self.shard_id,
            self.leader_term,
            self.state_machine_version,
            self.next_sequence,
            self.log_index,
            |req_id| self.dedup.get(req_id).copied(),
            |seq| self.jobs.get(&seq),
            leader_term,
            request,
            now_unix_ms,
        )?;
        let (assigned_job_id, next_index) = match validated {
            ValidatedCreate::Deduplicated(outcome) => return Ok(outcome),
            ValidatedCreate::Commit {
                assigned_job_id,
                next_index,
            } => (assigned_job_id, next_index),
        };

        if let Some(wal) = &mut self.wal {
            wal.append(&WalRecord {
                log_index: next_index,
                payload: WalPayload::Create {
                    assigned_job_id,
                    request,
                },
            })?;
        }

        self.apply_create_committed(next_index, assigned_job_id, request);
        Ok(CreateOutcome {
            job_id: assigned_job_id,
            deduplicated: false,
            log_index: next_index,
        })
    }

    /// Commit a [`PlacementRecord`] (`Assigned`, `MoveIntent`, or `MoveAborted`).
    ///
    /// - Enforces `leader_term` fencing and monotonic per-job `PlacementEpoch`.
    /// - `MoveIntent` reserves `epoch` (advancing `next_epoch`) without modifying
    ///   `current_placement`.
    /// - `MoveAborted` clears the open intent without modifying `current_placement`
    ///   and without reusing the taken epoch.
    /// - `Assigned` either commits an open `MoveIntent` (matching worker/attempt/epoch)
    ///   or sets/re-places `current_placement` at `epoch >= next_epoch`.
    pub fn append_placement(
        &mut self,
        leader_term: LeaderTerm,
        record: PlacementRecord,
    ) -> Result<PlacementOutcome, LogError> {
        let next_index = validate_placement_against(
            self.shard_id,
            self.leader_term,
            self.log_index,
            |seq| self.jobs.get(&seq),
            leader_term,
            record,
        )?;

        if let Some(wal) = &mut self.wal {
            wal.append(&WalRecord {
                log_index: next_index,
                payload: WalPayload::Placement(record),
            })?;
        }

        let next_epoch = self.apply_placement_committed(next_index, record);
        Ok(PlacementOutcome {
            record,
            next_epoch,
            log_index: next_index,
        })
    }

    /// Convenience helper to open a two-phase move intent reserving the job's `next_epoch`.
    pub fn begin_move(
        &mut self,
        leader_term: LeaderTerm,
        job_id: JobId,
        target_worker: WorkerId,
        attempt: Attempt,
        network_id: u64,
        egress_block: u64,
    ) -> Result<PlacementRecord, LogError> {
        self.check_leader_term(leader_term)?;
        if job_id.shard != self.shard_id {
            return Err(LogError::WrongShard {
                expected: self.shard_id,
                got: job_id.shard,
            });
        }
        let next_epoch = self
            .next_placement_epoch(job_id)
            .ok_or(LogError::JobNotFound(job_id))?;
        let intent = PlacementRecord {
            record_version: RECORD_VERSION,
            kind: PlacementKind::MoveIntent,
            job_id,
            worker_id: target_worker,
            epoch: next_epoch,
            network_id,
            egress_block,
            attempt,
            placed_at_unix_ms: 0,
        };
        self.append_placement(leader_term, intent).map(|o| o.record)
    }

    /// Convenience helper to commit an open move intent as the new authoritative placement.
    pub fn commit_move(
        &mut self,
        leader_term: LeaderTerm,
        job_id: JobId,
    ) -> Result<PlacementRecord, LogError> {
        self.check_leader_term(leader_term)?;
        if job_id.shard != self.shard_id {
            return Err(LogError::WrongShard {
                expected: self.shard_id,
                got: job_id.shard,
            });
        }
        let intent = self
            .open_move_intent(job_id)
            .ok_or(LogError::NoOpenMoveIntent(job_id))?;
        let committed = PlacementRecord {
            kind: PlacementKind::Assigned,
            ..intent
        };
        self.append_placement(leader_term, committed)
            .map(|o| o.record)
    }

    /// Convenience helper to abort an open move intent, leaving source placement intact.
    pub fn abort_move(
        &mut self,
        leader_term: LeaderTerm,
        job_id: JobId,
    ) -> Result<PlacementRecord, LogError> {
        self.check_leader_term(leader_term)?;
        if job_id.shard != self.shard_id {
            return Err(LogError::WrongShard {
                expected: self.shard_id,
                got: job_id.shard,
            });
        }
        let intent = self
            .open_move_intent(job_id)
            .ok_or(LogError::NoOpenMoveIntent(job_id))?;
        let aborted = PlacementRecord {
            kind: PlacementKind::MoveAborted,
            ..intent
        };
        self.append_placement(leader_term, aborted)
            .map(|o| o.record)
    }

    /// Commit an [`ExitRecord`] for a job.
    ///
    /// - Enforces `leader_term` fencing.
    /// - Accepts an exit ONLY when `(worker_id, attempt, epoch)` matches the job's
    ///   current placement (or matches an already-recorded terminal exit for deduplication).
    /// - [`ExitReason::Moved`] with a move intent open is non-terminal ([`ExitOutcome::NonTerminalMoved`]).
    ///   Without one it records a stop: the job is `Exited` with a `Moved` last exit and can be
    ///   resumed; a later terminal exit for the same placement cancels it (replaces the `Moved`).
    /// - Otherwise exits are recorded at most once (`exit_count == 1`); duplicate retries
    ///   return [`ExitOutcome::Deduplicated`] without modifying state or writing WAL.
    pub fn append_exit(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
    ) -> Result<ExitOutcome, LogError> {
        self.append_exit_with_result(leader_term, record, None)
    }

    /// Append an [`ExitRecord`] together with an optional result blob under strict `leader_term`
    /// fencing and current-placement matching.
    ///
    /// For a non-`ImageBuild` job with [`ExitReason::Moved`] and a non-zero `result`, records
    /// the manifest as owned by the job's tenant and sets `last_snapshot` (for the current
    /// incarnation) atomically in the same applied exit record. A non-zero `result` on a
    /// non-`ImageBuild` job with any other exit reason is refused with
    /// [`LogError::UnexpectedExitResult`].
    pub fn append_exit_with_result(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<ExitOutcome, LogError> {
        let next_index = match validate_exit_against(
            self.shard_id,
            self.leader_term,
            self.state_machine_version,
            self.log_index,
            |seq| self.jobs.get(&seq),
            leader_term,
            record,
            result,
        )? {
            ValidatedExit::Immediate(outcome) => return Ok(outcome),
            ValidatedExit::Commit { next_index } => next_index,
        };

        if let Some(wal) = &mut self.wal {
            wal.append(&WalRecord {
                log_index: next_index,
                payload: WalPayload::Exit { record, result },
            })?;
        }

        self.apply_exit_committed(next_index, record, result);
        Ok(ExitOutcome::Recorded {
            record,
            exit_count: 1,
            log_index: next_index,
        })
    }

    /// Read-only validation of an `ExitReason::Moved` exit under v1 (non-terminal) semantics.
    ///
    /// Used by `ReplicatedShardLog` when `effective_version < SHARD_SM_VERSION_V2` to return
    /// the exact v1 outcome (`NonTerminalMoved`, `Deduplicated`, or validation error) without
    /// proposing a Raft entry.
    pub(crate) fn validate_non_terminal_moved_exit(
        &self,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<ExitOutcome, LogError> {
        debug_assert_eq!(record.reason, ExitReason::Moved);
        match validate_exit_against(
            self.shard_id,
            self.leader_term,
            SHARD_SM_VERSION_V1,
            self.log_index,
            |seq| self.jobs.get(&seq),
            self.leader_term,
            record,
            result,
        )? {
            ValidatedExit::Immediate(outcome) => Ok(outcome),
            ValidatedExit::Commit { .. } => {
                unreachable!("Moved exit under SHARD_SM_VERSION_V1 never commits")
            }
        }
    }

    /// Flush buffered WAL writes to the OS page cache (no-op in in-memory mode).
    pub fn flush(&mut self) -> Result<(), LogError> {
        if let Some(wal) = &mut self.wal {
            wal.flush()?;
        }
        Ok(())
    }

    /// Flush buffered WAL writes and `fdatasync` to durable storage (group commit boundary).
    pub fn sync(&mut self) -> Result<(), LogError> {
        if let Some(wal) = &mut self.wal {
            wal.sync()?;
        }
        Ok(())
    }

    pub(crate) fn prepare_compact_snapshot(
        &self,
        now_unix_ms: u64,
    ) -> Result<(Vec<u8>, LeaderTerm), LogError> {
        let snapshot_bytes = self.encode_snapshot_filtered(Some(now_unix_ms))?;
        Ok((snapshot_bytes, self.leader_term))
    }

    pub(crate) fn finish_compact(&mut self, now_unix_ms: u64) -> CompactionStats {
        let before = self.dedup.len();
        self.dedup
            .retain(|_, entry| now_unix_ms <= entry.deadline_unix_ms);
        let retained = self.dedup.len();

        CompactionStats {
            pruned_dedup_entries: before - retained,
            retained_dedup_entries: retained,
            job_count: self.jobs.len(),
            snapshot_log_index: self.log_index,
        }
    }

    /// Compact the shard log at timestamp `now_unix_ms`.
    ///
    /// Retains every `RequestId` dedup entry where `now_unix_ms <= deadline_unix_ms`,
    /// prunes expired entries (`now_unix_ms > deadline_unix_ms`), and — when file-backed —
    /// atomically writes a compacted snapshot and rotates the WAL.
    pub fn compact(&mut self, now_unix_ms: u64) -> Result<CompactionStats, LogError> {
        if self.wal.is_some() {
            let (snapshot_bytes, term) = self.prepare_compact_snapshot(now_unix_ms)?;
            if let Some(wal) = &mut self.wal {
                wal.write_snapshot_and_rotate(&snapshot_bytes, term)?;
            }
        }
        Ok(self.finish_compact(now_unix_ms))
    }

    /// Serialize the full shard state machine into a versioned, checksummed snapshot byte vector.
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, LogError> {
        self.encode_snapshot_filtered(None)
    }

    /// Reconstruct an in-memory [`ShardLog`] from snapshot bytes produced by [`Self::encode_snapshot`].
    pub fn from_snapshot(bytes: &[u8]) -> Result<Self, LogError> {
        if bytes.len() < SNAPSHOT_HEADER_LEN {
            return Err(LogError::Corruption(format!(
                "snapshot truncated: {} bytes",
                bytes.len()
            )));
        }
        if bytes[0..4] != SNAPSHOT_MAGIC {
            return Err(LogError::Corruption(format!(
                "invalid snapshot magic: {:?}",
                &bytes[0..4]
            )));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        if version != SNAPSHOT_FORMAT_VERSION {
            return Err(LogError::Corruption(format!(
                "unsupported snapshot format version: {version}"
            )));
        }
        if bytes[6..8] != [0, 0] || bytes[20..24] != [0, 0, 0, 0] {
            return Err(LogError::Corruption(
                "non-zero reserved bytes in snapshot header".into(),
            ));
        }
        let payload_len_u64 = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let payload_len = usize::try_from(payload_len_u64).map_err(|_| {
            LogError::Corruption(format!("snapshot payload_len overflow: {payload_len_u64}"))
        })?;
        let expected_crc = u32::from_le_bytes(bytes[16..20].try_into().unwrap());

        let expected_total = SNAPSHOT_HEADER_LEN
            .checked_add(payload_len)
            .ok_or_else(|| {
                LogError::Corruption(format!("snapshot total length overflow: {payload_len_u64}"))
            })?;
        if bytes.len() != expected_total {
            return Err(LogError::Corruption(format!(
                "snapshot payload length mismatch: expected {expected_total}, got {}",
                bytes.len()
            )));
        }

        let payload = &bytes[SNAPSHOT_HEADER_LEN..];
        let actual_crc = crc32(payload);
        if actual_crc != expected_crc {
            return Err(LogError::Corruption(format!(
                "snapshot CRC mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let mut cur = SnapCursor::new(payload);
        let shard_id = cur.get_u16()?;
        let reserved = cur.get_u16()?;
        if reserved != 0 {
            return Err(LogError::Corruption(
                "non-zero reserved bytes in snapshot metadata".into(),
            ));
        }
        let leader_term = LeaderTerm(cur.get_u64()?);
        let next_sequence = cur.get_u64()?;
        if next_sequence == 0 {
            return Err(LogError::Corruption(
                "snapshot next_sequence must be >= 1".into(),
            ));
        }
        let log_index = cur.get_u64()?;

        let dedup_count_u64 = cur.get_u64()?;
        let dedup_count = usize::try_from(dedup_count_u64).map_err(|_| {
            LogError::Corruption(format!("snapshot dedup_count overflow: {dedup_count_u64}"))
        })?;
        if dedup_count > cur.remaining() / MIN_DEDUP_ENTRY_LEN {
            return Err(LogError::Corruption(format!(
                "snapshot dedup_count {dedup_count} exceeds remaining {} bytes",
                cur.remaining()
            )));
        }
        let mut dedup =
            HashMap::with_capacity_and_hasher(dedup_count.min(65_536), FastBuildHasher::new());
        for _ in 0..dedup_count {
            let request_id = cur.get_array::<16>()?;
            let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
            let deadline_unix_ms = cur.get_u64()?;
            if job_id.shard != shard_id
                || job_id.sequence == 0
                || job_id.sequence == u64::MAX
                || next_sequence <= job_id.sequence
            {
                return Err(LogError::Corruption(format!(
                    "invalid dedup job_id {:?} in snapshot for shard {shard_id} (next_sequence={next_sequence})",
                    job_id
                )));
            }
            if dedup
                .insert(
                    request_id,
                    DedupEntry {
                        job_id,
                        deadline_unix_ms,
                    },
                )
                .is_some()
            {
                return Err(LogError::Corruption(
                    "duplicate request_id in snapshot dedup table".into(),
                ));
            }
        }

        let job_count_u64 = cur.get_u64()?;
        let job_count = usize::try_from(job_count_u64).map_err(|_| {
            LogError::Corruption(format!("snapshot job_count overflow: {job_count_u64}"))
        })?;
        if job_count > cur.remaining() / MIN_JOB_ENTRY_LEN {
            return Err(LogError::Corruption(format!(
                "snapshot job_count {job_count} exceeds remaining {} bytes",
                cur.remaining()
            )));
        }
        let mut jobs = JobTable::new();
        let mut placements = HashMap::with_hasher(FastBuildHasher::new());
        let mut open_move_sequences = Vec::new();

        for _ in 0..job_count {
            let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
            if job_id.shard != shard_id || job_id.sequence == 0 || job_id.sequence == u64::MAX {
                return Err(LogError::Corruption(format!(
                    "invalid job_id {:?} in snapshot for shard {shard_id}",
                    job_id
                )));
            }
            if next_sequence <= job_id.sequence {
                return Err(LogError::Corruption(format!(
                    "snapshot next_sequence ({next_sequence}) <= job sequence ({})",
                    job_id.sequence
                )));
            }
            if jobs.contains_key(&job_id.sequence) {
                return Err(LogError::Corruption(format!(
                    "duplicate job sequence {} in snapshot",
                    job_id.sequence
                )));
            }
            let state = JobState::from_u8(cur.get_u8()?)?;
            let flags = cur.get_u8()?;
            if flags & !0x1F != 0 {
                return Err(LogError::Corruption(
                    "unknown job flags bits in snapshot".into(),
                ));
            }
            let next_epoch = PlacementEpoch(cur.get_u64()?);
            if next_epoch.0 == 0 {
                return Err(LogError::Corruption(format!(
                    "snapshot job {:?} next_epoch must be >= 1",
                    job_id
                )));
            }
            let exit_count = cur.get_u64()?;
            let total_exits = cur.get_u64()?;
            let incarnation = cur.get_u64()?;
            if incarnation == 0 {
                return Err(LogError::Corruption(format!(
                    "snapshot job {:?} incarnation must be >= 1",
                    job_id
                )));
            }
            let created_log_index = cur.get_u64()?;
            let updated_log_index = cur.get_u64()?;

            let create_bytes = cur.get_array::<{ JobCreateRequest::WIRE_LEN }>()?;
            let create_request = JobCreateRequest::decode(&create_bytes)?;

            let current_placement = if flags & 0x01 != 0 {
                let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                let p = PlacementRecord::decode(&p_bytes)?;
                if p.kind != PlacementKind::Assigned || p.job_id != job_id || p.epoch >= next_epoch
                {
                    return Err(LogError::Corruption(format!(
                        "invalid current_placement in snapshot for job {:?}: {:?}",
                        job_id, p
                    )));
                }
                Some(p)
            } else {
                None
            };
            let open_move_intent = if flags & 0x02 != 0 {
                let m_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                let m = PlacementRecord::decode(&m_bytes)?;
                if m.kind != PlacementKind::MoveIntent
                    || m.job_id != job_id
                    || m.epoch >= next_epoch
                {
                    return Err(LogError::Corruption(format!(
                        "invalid open_move_intent in snapshot for job {:?}: {:?}",
                        job_id, m
                    )));
                }
                Some(m)
            } else {
                None
            };
            let last_exit = if flags & 0x04 != 0 {
                let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                let e = ExitRecord::decode(&e_bytes)?;
                if e.job_id != job_id {
                    return Err(LogError::Corruption(format!(
                        "invalid last_exit in snapshot for job {:?}: {:?}",
                        job_id, e
                    )));
                }
                Some(e)
            } else {
                None
            };
            let (last_snapshot, last_snapshot_incarnation) = if flags & 0x08 != 0 {
                let digest = cur.get_array::<32>()?;
                if digest == [0u8; 32] {
                    return Err(LogError::Corruption(format!(
                        "invalid zero last_snapshot in snapshot for job {:?}",
                        job_id
                    )));
                }
                let snap_inc = cur.get_u64()?;
                if snap_inc == 0 || snap_inc > incarnation {
                    return Err(LogError::Corruption(format!(
                        "invalid last_snapshot_incarnation {snap_inc} in snapshot for job {:?} (incarnation={incarnation})",
                        job_id
                    )));
                }
                (Some(digest), snap_inc)
            } else {
                (None, 0)
            };
            let result = if flags & 0x10 != 0 {
                Some(BlobId::from_bytes(cur.get_array::<{ BlobId::WIRE_LEN }>()?))
            } else {
                None
            };

            match state {
                JobState::Pending => {
                    if current_placement.is_some()
                        || open_move_intent.is_some()
                        || last_exit.is_some()
                        || exit_count != 0
                        || result.is_some()
                    {
                        return Err(LogError::Corruption(
                            "pending job in snapshot has placement, move intent, exit, or result"
                                .into(),
                        ));
                    }
                }
                JobState::Placed | JobState::Running => {
                    if current_placement.is_none()
                        || last_exit.is_some()
                        || exit_count != 0
                        || result.is_some()
                    {
                        return Err(LogError::Corruption(
                            "placed/running job in snapshot missing placement or has exit or result"
                                .into(),
                        ));
                    }
                }
                JobState::Exited => {
                    let Some(exit) = last_exit else {
                        return Err(LogError::Corruption(
                            "exited job in snapshot has invalid placement/exit state".into(),
                        ));
                    };
                    if current_placement.is_some() || open_move_intent.is_some() || exit_count != 1
                    {
                        return Err(LogError::Corruption(
                            "exited job in snapshot has invalid placement/exit state".into(),
                        ));
                    }
                    if let Err(err) =
                        validate_exit_result_for(create_request.kind, exit.reason, result)
                    {
                        return Err(LogError::Corruption(format!(
                            "invalid result blob in snapshot for job {:?}: {err}",
                            job_id
                        )));
                    }
                }
            }

            if let Some(p) = current_placement {
                placements.insert(job_id.sequence, p);
            }
            if open_move_intent.is_some() {
                open_move_sequences.push(job_id.sequence);
            }

            jobs.insert(
                job_id.sequence,
                JobEntry {
                    job_id,
                    create_request,
                    state,
                    current_placement,
                    open_move_intent,
                    next_epoch,
                    last_exit,
                    exit_count,
                    total_exits,
                    incarnation,
                    created_log_index,
                    updated_log_index,
                    last_snapshot,
                    last_snapshot_incarnation,
                    result,
                },
            );
        }

        // Trailing section, written only when non-empty so older snapshots stay readable.
        let mut manifest_owners = BTreeSet::new();
        if cur.remaining() != 0 {
            let count = cur.get_u64()?;
            if count == 0 || count != (cur.remaining() / MANIFEST_OWNER_LEN) as u64 {
                return Err(LogError::Corruption(format!(
                    "snapshot manifest owner count {count} does not match remaining {} bytes",
                    cur.remaining()
                )));
            }
            for _ in 0..count {
                let owner = (cur.get_u64()?, cur.get_array::<32>()?);
                if manifest_owners.last().is_some_and(|last| *last >= owner) {
                    return Err(LogError::Corruption(
                        "snapshot manifest owners are not strictly ascending".into(),
                    ));
                }
                manifest_owners.insert(owner);
            }
        }
        if cur.remaining() != 0 {
            return Err(LogError::Corruption(format!(
                "snapshot has {} trailing bytes",
                cur.remaining()
            )));
        }

        Ok(Self {
            shard_id,
            leader_term,
            next_sequence,
            log_index,
            dedup,
            placements,
            open_move_sequences,
            jobs,
            manifest_owners,
            state_machine_version: CURRENT_SHARD_SM_VERSION,
            wal: None,
        })
    }

    #[inline]
    fn check_leader_term(&self, leader_term: LeaderTerm) -> Result<(), LogError> {
        if leader_term < self.leader_term {
            return Err(LogError::StaleLeaderTerm {
                current: self.leader_term,
                got: leader_term,
            });
        }
        if leader_term > self.leader_term {
            return Err(LogError::FutureLeaderTerm {
                current: self.leader_term,
                got: leader_term,
            });
        }
        Ok(())
    }

    /// A create whose flags claim its manifest makes it the tenant's in the step that applies the
    /// create. No job's `last_snapshot` changes: the manifest was taken from another job, which
    /// would not resume from it. For a create only: a resume's record keeps the job's bit
    /// (`resumed_record`) and claims nothing, or resuming a fork's child would give back a
    /// snapshot the tenant deleted.
    #[inline]
    fn claim_manifest(&mut self, request: &JobCreateRequest) {
        if request.flags.claims_manifest() {
            self.manifest_owners
                .insert((request.tenant_id, request.manifest_digest));
        }
    }

    fn apply_create_committed(&mut self, log_index: u64, job_id: JobId, request: JobCreateRequest) {
        self.log_index = log_index;
        self.dedup.insert(
            request.request_id,
            DedupEntry {
                job_id,
                deadline_unix_ms: request.deadline_unix_ms,
            },
        );

        match request.flags.mode() {
            CreateMode::Create => {
                self.next_sequence = self.next_sequence.max(job_id.sequence + 1);
                self.jobs.insert(
                    job_id.sequence,
                    JobEntry {
                        job_id,
                        create_request: request,
                        state: JobState::Pending,
                        current_placement: None,
                        open_move_intent: None,
                        next_epoch: PlacementEpoch(1),
                        last_exit: None,
                        exit_count: 0,
                        total_exits: 0,
                        incarnation: 1,
                        created_log_index: log_index,
                        updated_log_index: log_index,
                        last_snapshot: None,
                        last_snapshot_incarnation: 0,
                        result: None,
                    },
                );
                self.claim_manifest(&request);
            }
            CreateMode::Resume => {
                let prev_next_sequence = self.next_sequence;
                assert!(
                    job_id.sequence < self.next_sequence,
                    "resume must target an existing job below next_sequence"
                );
                self.placements.remove(&job_id.sequence);
                let existing = self
                    .jobs
                    .get_mut(&job_id.sequence)
                    .expect("validated resumed job exists");
                existing.create_request = resumed_record(&existing.create_request, request);
                existing.state = JobState::Pending;
                existing.current_placement = None;
                existing.open_move_intent = None;
                existing.last_exit = None;
                existing.result = None;
                existing.exit_count = 0;
                existing.incarnation = existing.incarnation.saturating_add(1);
                existing.updated_log_index = log_index;
                assert_eq!(
                    self.next_sequence, prev_next_sequence,
                    "resume must never advance next_sequence"
                );
            }
        }
    }

    fn apply_placement_committed(
        &mut self,
        log_index: u64,
        record: PlacementRecord,
    ) -> PlacementEpoch {
        self.log_index = log_index;
        let entry = self
            .jobs
            .get_mut(&record.job_id.sequence)
            .expect("validated job exists");
        entry.updated_log_index = log_index;

        match record.kind {
            PlacementKind::Assigned => {
                if entry.open_move_intent.take().is_some() {
                    self.open_move_sequences
                        .retain(|&s| s != record.job_id.sequence);
                } else {
                    entry.next_epoch = PlacementEpoch(record.epoch.0 + 1);
                }
                entry.current_placement = Some(record);
                entry.state = JobState::Placed;
                self.placements.insert(record.job_id.sequence, record);
            }
            PlacementKind::MoveIntent => {
                entry.open_move_intent = Some(record);
                entry.next_epoch = PlacementEpoch(record.epoch.0 + 1);
                self.open_move_sequences.push(record.job_id.sequence);
                // `current_placement` and `self.placements` remain unchanged.
            }
            PlacementKind::MoveAborted => {
                if entry.open_move_intent.take().is_some() {
                    self.open_move_sequences
                        .retain(|&s| s != record.job_id.sequence);
                }
                // `current_placement`, `self.placements`, and `next_epoch` remain unchanged.
            }
        }
        entry.next_epoch
    }

    fn apply_exit_committed(&mut self, log_index: u64, record: ExitRecord, result: Option<BlobId>) {
        self.log_index = log_index;
        self.placements.remove(&record.job_id.sequence);
        let entry = self
            .jobs
            .get_mut(&record.job_id.sequence)
            .expect("validated job exists");
        if entry.open_move_intent.take().is_some() {
            self.open_move_sequences
                .retain(|&s| s != record.job_id.sequence);
        }
        if let Some(owner) = apply_exit_to_entry(entry, log_index, record, result) {
            self.manifest_owners.insert(owner);
        }
    }

    pub(crate) fn apply_term_advance_committed(
        &mut self,
        log_index: u64,
        new_term: LeaderTerm,
    ) -> Vec<PlacementRecord> {
        self.log_index = log_index;
        self.leader_term = new_term;

        let mut aborted = Vec::with_capacity(self.open_move_sequences.len());
        for seq in self.open_move_sequences.drain(..) {
            if let Some(entry) = self.jobs.get_mut(&seq)
                && let Some(intent) = entry.open_move_intent.take()
            {
                entry.updated_log_index = log_index;
                aborted.push(PlacementRecord {
                    kind: PlacementKind::MoveAborted,
                    ..intent
                });
            }
        }
        aborted.sort_by_key(|p| p.job_id);
        aborted
    }

    /// Apply a pre-validated, already-durable [`WalRecord`] produced by [`StagedBatch`]
    /// to this in-memory [`ShardLog`].
    pub(crate) fn apply_wal_record_committed(&mut self, record: &WalRecord) {
        match &record.payload {
            WalPayload::Create {
                assigned_job_id,
                request,
            } => self.apply_create_committed(record.log_index, *assigned_job_id, *request),
            WalPayload::Placement(placement) => {
                let _ = self.apply_placement_committed(record.log_index, *placement);
            }
            WalPayload::Exit {
                record: exit,
                result,
            } => {
                self.apply_exit_committed(record.log_index, *exit, *result);
            }
            WalPayload::TermAdvance(new_term) => {
                let _ = self.apply_term_advance_committed(record.log_index, *new_term);
            }
            WalPayload::ManifestOwner {
                tenant_id,
                manifest,
                job_id,
                capture_incarnation,
            } => {
                self.apply_record_manifest_owner_committed(
                    record.log_index,
                    *tenant_id,
                    *manifest,
                    *job_id,
                    *capture_incarnation,
                );
            }
            WalPayload::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => {
                self.log_index = record.log_index;
                self.apply_remove_manifest_owner_committed(*tenant_id, *manifest);
            }
        }
    }

    fn replay_wal_record(&mut self, record: WalRecord) -> Result<(), LogError> {
        let idx = record.log_index;
        match record.payload {
            WalPayload::Create {
                assigned_job_id,
                request,
            } => {
                if assigned_job_id.shard != self.shard_id
                    || assigned_job_id.sequence == 0
                    || assigned_job_id.sequence == u64::MAX
                {
                    return Err(LogError::Corruption(format!(
                        "invalid assigned job_id {:?} in WAL at index {idx}",
                        assigned_job_id
                    )));
                }
                match request.flags.mode() {
                    CreateMode::Create => {
                        if assigned_job_id.sequence < self.next_sequence
                            || self.jobs.contains_key(&assigned_job_id.sequence)
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL create has non-monotonic or duplicate job {:?} at index {idx}",
                                assigned_job_id
                            )));
                        }
                    }
                    CreateMode::Resume => {
                        if assigned_job_id != request.job_id
                            || assigned_job_id.sequence >= self.next_sequence
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL resume job_id {:?} invalid at index {idx}",
                                assigned_job_id
                            )));
                        }
                        let Some(existing) = self.jobs.get(&assigned_job_id.sequence) else {
                            return Err(LogError::Corruption(format!(
                                "WAL resume targets unknown job {:?} at index {idx}",
                                assigned_job_id
                            )));
                        };
                        if existing.state.is_live() {
                            return Err(LogError::Corruption(format!(
                                "WAL resume targets already-live job {:?} at index {idx}",
                                assigned_job_id
                            )));
                        }
                        if existing.create_request.kind != request.kind
                            || existing.create_request.runtime != request.runtime
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL resume kind or runtime mismatch for job {:?} at index {idx}",
                                assigned_job_id
                            )));
                        }
                    }
                }
                self.apply_create_committed(idx, assigned_job_id, request);
            }
            WalPayload::Placement(p) => {
                if p.job_id.shard != self.shard_id {
                    return Err(LogError::Corruption(format!(
                        "WAL placement for wrong shard {:?} (expected {}) at index {idx}",
                        p.job_id, self.shard_id
                    )));
                }
                if p.epoch.0 == u64::MAX {
                    return Err(LogError::Corruption(format!(
                        "WAL placement epoch overflow at index {idx}"
                    )));
                }
                let Some(entry) = self.jobs.get(&p.job_id.sequence) else {
                    return Err(LogError::Corruption(format!(
                        "WAL placement for unknown job {:?} at index {idx}",
                        p.job_id
                    )));
                };
                if !entry.state.is_live() {
                    return Err(LogError::Corruption(format!(
                        "WAL placement for exited job {:?} at index {idx}",
                        p.job_id
                    )));
                }
                match p.kind {
                    PlacementKind::MoveIntent => {
                        if entry.current_placement.is_none()
                            || entry.open_move_intent.is_some()
                            || p.epoch < entry.next_epoch
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL MoveIntent invalid state for job {:?} at index {idx}",
                                p.job_id
                            )));
                        }
                    }
                    PlacementKind::MoveAborted => {
                        let Some(intent) = entry.open_move_intent else {
                            return Err(LogError::Corruption(format!(
                                "WAL MoveAborted without open intent for job {:?} at index {idx}",
                                p.job_id
                            )));
                        };
                        if p.worker_id != intent.worker_id
                            || p.attempt != intent.attempt
                            || p.epoch != intent.epoch
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL MoveAborted mismatches open intent for job {:?} at index {idx}",
                                p.job_id
                            )));
                        }
                    }
                    PlacementKind::Assigned => {
                        if let Some(intent) = entry.open_move_intent {
                            if p.worker_id != intent.worker_id
                                || p.attempt != intent.attempt
                                || p.epoch != intent.epoch
                            {
                                return Err(LogError::Corruption(format!(
                                    "WAL Assigned mismatches open intent for job {:?} at index {idx}",
                                    p.job_id
                                )));
                            }
                        } else if p.epoch < entry.next_epoch {
                            return Err(LogError::Corruption(format!(
                                "WAL Assigned has stale epoch for job {:?} at index {idx}",
                                p.job_id
                            )));
                        }
                    }
                }
                self.apply_placement_committed(idx, p);
            }
            WalPayload::Exit { record: e, result } => {
                if e.job_id.shard != self.shard_id {
                    return Err(LogError::Corruption(format!(
                        "WAL exit for wrong shard {:?} (expected {}) at index {idx}",
                        e.job_id, self.shard_id
                    )));
                }
                let Some(entry) = self.jobs.get(&e.job_id.sequence) else {
                    return Err(LogError::Corruption(format!(
                        "WAL exit for unknown job {:?} at index {idx}",
                        e.job_id
                    )));
                };
                if let Err(err) =
                    validate_exit_result_for(entry.create_request.kind, e.reason, result)
                {
                    return Err(LogError::Corruption(format!(
                        "WAL exit has invalid result for job {:?} at index {idx}: {err}",
                        e.job_id
                    )));
                }
                if !entry.state.is_live() {
                    let cancels_stop = entry.last_exit.is_some_and(|prev| {
                        prev.reason == ExitReason::Moved
                            && e.reason != ExitReason::Moved
                            && (prev.worker_id, prev.attempt, prev.epoch)
                                == (e.worker_id, e.attempt, e.epoch)
                    });
                    if !cancels_stop {
                        return Err(LogError::Corruption(format!(
                            "WAL exit for already-exited job {:?} at index {idx}",
                            e.job_id
                        )));
                    }
                    self.apply_exit_committed(idx, e, result);
                    return Ok(());
                }
                if e.reason == ExitReason::Moved && entry.open_move_intent.is_some() {
                    return Err(LogError::Corruption(format!(
                        "WAL contains non-terminal ExitReason::Moved for job {:?} at index {idx}",
                        e.job_id
                    )));
                }
                let Some(cur) = entry.current_placement else {
                    return Err(LogError::Corruption(format!(
                        "WAL exit for unplaced job {:?} at index {idx}",
                        e.job_id
                    )));
                };
                if (e.worker_id, e.attempt, e.epoch) != (cur.worker_id, cur.attempt, cur.epoch) {
                    return Err(LogError::Corruption(format!(
                        "WAL exit mismatches current placement for job {:?} at index {idx}",
                        e.job_id
                    )));
                }
                self.apply_exit_committed(idx, e, result);
            }
            WalPayload::TermAdvance(term) => {
                if term <= self.leader_term {
                    return Err(LogError::Corruption(format!(
                        "non-monotonic leader term {} <= {} in WAL at index {idx}",
                        term.0, self.leader_term.0
                    )));
                }
                let _ = self.apply_term_advance_committed(idx, term);
            }
            WalPayload::ManifestOwner {
                tenant_id,
                manifest,
                job_id,
                capture_incarnation,
            } => {
                if manifest == [0u8; 32] {
                    return Err(LogError::Corruption(format!(
                        "WAL manifest owner has zero digest at index {idx}"
                    )));
                }
                if job_id.shard != self.shard_id {
                    return Err(LogError::Corruption(format!(
                        "WAL manifest owner for wrong shard {:?} (expected {}) at index {idx}",
                        job_id, self.shard_id
                    )));
                }
                if !self.jobs.contains_key(&job_id.sequence) {
                    return Err(LogError::Corruption(format!(
                        "WAL manifest owner for unknown job {job_id:?} at index {idx}"
                    )));
                }
                self.apply_record_manifest_owner_committed(
                    idx,
                    tenant_id,
                    manifest,
                    job_id,
                    capture_incarnation,
                );
            }
            WalPayload::RemoveManifestOwner {
                tenant_id,
                manifest,
            } => {
                if manifest == [0u8; 32] {
                    return Err(LogError::Corruption(format!(
                        "WAL remove manifest owner has zero digest at index {idx}"
                    )));
                }
                self.log_index = idx;
                self.apply_remove_manifest_owner_committed(tenant_id, manifest);
            }
        }
        Ok(())
    }

    fn encode_snapshot_filtered(&self, prune_at_unix_ms: Option<u64>) -> Result<Vec<u8>, LogError> {
        let mut dedup_entries: Vec<(RequestId, DedupEntry)> = self
            .dedup
            .iter()
            .filter(|(_, entry)| match prune_at_unix_ms {
                Some(now) => now <= entry.deadline_unix_ms,
                None => true,
            })
            .map(|(&k, &v)| (k, v))
            .collect();
        dedup_entries.sort_unstable_by_key(|(req_id, _)| *req_id);

        let mut job_entries: Vec<&JobEntry> = self.jobs.values().collect();
        job_entries.sort_unstable_by_key(|e| e.job_id);

        let estimated_payload = 44 + dedup_entries.len() * 34 + job_entries.len() * 384;
        let mut out = Vec::with_capacity(SNAPSHOT_HEADER_LEN + estimated_payload);
        out.resize(SNAPSHOT_HEADER_LEN, 0);

        out.extend_from_slice(&self.shard_id.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.leader_term.0.to_le_bytes());
        out.extend_from_slice(&self.next_sequence.to_le_bytes());
        out.extend_from_slice(&self.log_index.to_le_bytes());

        out.extend_from_slice(&(dedup_entries.len() as u64).to_le_bytes());
        for (req_id, entry) in &dedup_entries {
            out.extend_from_slice(req_id);
            out.extend_from_slice(&entry.job_id.to_le_bytes());
            out.extend_from_slice(&entry.deadline_unix_ms.to_le_bytes());
        }

        out.extend_from_slice(&(job_entries.len() as u64).to_le_bytes());
        for entry in &job_entries {
            out.extend_from_slice(&entry.job_id.to_le_bytes());
            out.push(entry.state as u8);
            let mut flags = 0u8;
            if entry.current_placement.is_some() {
                flags |= 0x01;
            }
            if entry.open_move_intent.is_some() {
                flags |= 0x02;
            }
            if entry.last_exit.is_some() {
                flags |= 0x04;
            }
            if entry.last_snapshot.is_some() {
                flags |= 0x08;
            }
            if entry.result.is_some() {
                flags |= 0x10;
            }
            out.push(flags);
            out.extend_from_slice(&entry.next_epoch.0.to_le_bytes());
            out.extend_from_slice(&entry.exit_count.to_le_bytes());
            out.extend_from_slice(&entry.total_exits.to_le_bytes());
            out.extend_from_slice(&entry.incarnation.to_le_bytes());
            out.extend_from_slice(&entry.created_log_index.to_le_bytes());
            out.extend_from_slice(&entry.updated_log_index.to_le_bytes());
            out.extend_from_slice(&entry.create_request.encode()?);
            if let Some(p) = &entry.current_placement {
                out.extend_from_slice(&p.encode()?);
            }
            if let Some(m) = &entry.open_move_intent {
                out.extend_from_slice(&m.encode()?);
            }
            if let Some(e) = &entry.last_exit {
                out.extend_from_slice(&e.encode()?);
            }
            if let Some(snap) = &entry.last_snapshot {
                out.extend_from_slice(snap);
                out.extend_from_slice(&entry.last_snapshot_incarnation.to_le_bytes());
            }
            if let Some(result) = &entry.result {
                out.extend_from_slice(&result.to_bytes());
            }
        }

        if !self.manifest_owners.is_empty() {
            out.extend_from_slice(&(self.manifest_owners.len() as u64).to_le_bytes());
            for (tenant_id, manifest) in &self.manifest_owners {
                out.extend_from_slice(&tenant_id.to_le_bytes());
                out.extend_from_slice(manifest);
            }
        }

        let payload_len = (out.len() - SNAPSHOT_HEADER_LEN) as u64;
        let checksum = crc32(&out[SNAPSHOT_HEADER_LEN..]);
        out[0..4].copy_from_slice(&SNAPSHOT_MAGIC);
        out[4..6].copy_from_slice(&SNAPSHOT_FORMAT_VERSION.to_le_bytes());
        // out[6..8] reserved zero
        out[8..16].copy_from_slice(&payload_len.to_le_bytes());
        out[16..20].copy_from_slice(&checksum.to_le_bytes());
        // out[20..24] reserved zero
        Ok(out)
    }
}

/// The owner set is v2 state, so a create that writes it needs a v2 shard, as
/// `record_manifest_owner` does.
#[inline]
fn check_claims_manifest(
    version: ShardStateMachineVersion,
    request: &JobCreateRequest,
) -> Result<(), LogError> {
    if request.flags.claims_manifest() && version < SHARD_SM_VERSION_V2 {
        return Err(LogError::UnsupportedCapability {
            feature: "create_claims_manifest",
            required: SHARD_SM_VERSION_V2,
            effective: version,
        });
    }
    Ok(())
}

/// The record a job holds once `resume` is applied. A job's record is replaced by each resume,
/// so what its create settled is carried over from `prev`, whatever the request said of it:
/// whether the create claimed its manifest, and the create's request id. A resume claims
/// nothing itself.
#[inline]
fn resumed_record(prev: &JobCreateRequest, mut resume: JobCreateRequest) -> JobCreateRequest {
    resume.flags = resume
        .flags
        .with_claims_manifest(prev.flags.claims_manifest());
    resume.origin_request_id = prev.creating_request_id();
    resume
}

fn validate_create_request(req: &JobCreateRequest) -> Result<(), LogError> {
    req.encode()?;
    Ok(())
}

struct SnapCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SnapCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn get_slice(&mut self, len: usize) -> Result<&'a [u8], LogError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| LogError::Corruption("snapshot offset overflow".into()))?;
        if end > self.buf.len() {
            return Err(LogError::Corruption(format!(
                "snapshot truncated: needed {end} bytes, have {}",
                self.buf.len()
            )));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn get_array<const N: usize>(&mut self) -> Result<[u8; N], LogError> {
        Ok(self.get_slice(N)?.try_into().unwrap())
    }

    fn get_u8(&mut self) -> Result<u8, LogError> {
        Ok(self.get_array::<1>()?[0])
    }

    fn get_u16(&mut self) -> Result<u16, LogError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u64(&mut self) -> Result<u64, LogError> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }
}

enum ValidatedCreate {
    Deduplicated(CreateOutcome),
    Commit {
        assigned_job_id: JobId,
        next_index: u64,
    },
}

enum ValidatedExit {
    Immediate(ExitOutcome),
    Commit { next_index: u64 },
}

fn check_leader_term_against(current: LeaderTerm, got: LeaderTerm) -> Result<(), LogError> {
    if got < current {
        return Err(LogError::StaleLeaderTerm { current, got });
    }
    if got > current {
        return Err(LogError::FutureLeaderTerm { current, got });
    }
    Ok(())
}

fn assign_job_id(shard_id: ShardId, sequence: u64) -> Result<JobId, LogError> {
    if sequence >= 1 << JobId::PRIVATE_NETWORK_SEQUENCE_BITS {
        return Err(LogError::CounterOverflow("job_sequence"));
    }
    Ok(JobId::new(shard_id, sequence))
}

#[allow(clippy::too_many_arguments)]
fn validate_create_against<'a, D, J>(
    shard_id: ShardId,
    current_term: LeaderTerm,
    state_machine_version: ShardStateMachineVersion,
    next_sequence: u64,
    log_index: u64,
    dedup_get: D,
    job_get: J,
    leader_term: LeaderTerm,
    request: JobCreateRequest,
    now_unix_ms: u64,
) -> Result<ValidatedCreate, LogError>
where
    D: Fn(&RequestId) -> Option<DedupEntry>,
    J: Fn(u64) -> Option<&'a JobEntry>,
{
    check_leader_term_against(current_term, leader_term)?;
    validate_create_request(&request)?;

    if let Some(existing) = dedup_get(&request.request_id) {
        if now_unix_ms > existing.deadline_unix_ms || now_unix_ms > request.deadline_unix_ms {
            return Err(LogError::RequestExpired {
                request_id: request.request_id,
                deadline_unix_ms: existing.deadline_unix_ms.min(request.deadline_unix_ms),
                now_unix_ms,
            });
        }
        if request.flags.mode() == CreateMode::Resume && existing.job_id != request.job_id {
            return Err(LogError::RequestIdConflict {
                request_id: request.request_id,
                existing_job_id: existing.job_id,
                requested_job_id: request.job_id,
            });
        }
        return Ok(ValidatedCreate::Deduplicated(CreateOutcome {
            job_id: existing.job_id,
            deduplicated: true,
            log_index,
        }));
    }

    if now_unix_ms > request.deadline_unix_ms {
        return Err(LogError::RequestExpired {
            request_id: request.request_id,
            deadline_unix_ms: request.deadline_unix_ms,
            now_unix_ms,
        });
    }

    let assigned_job_id = match request.flags.mode() {
        CreateMode::Create => {
            check_claims_manifest(state_machine_version, &request)?;
            assign_job_id(shard_id, next_sequence)?
        }
        CreateMode::Resume => {
            let target = request.job_id;
            if target.shard != shard_id {
                return Err(LogError::WrongShard {
                    expected: shard_id,
                    got: target.shard,
                });
            }
            if target.sequence == 0 {
                return Err(LogError::InvalidJobId(target));
            }
            let existing = job_get(target.sequence).ok_or(LogError::JobNotFound(target))?;
            if existing.state.is_live() {
                return Err(LogError::JobAlreadyLive(target));
            }
            if existing.create_request.kind != request.kind {
                return Err(LogError::JobKindMismatch {
                    job_id: target,
                    expected: existing.create_request.kind,
                    got: request.kind,
                });
            }
            if existing.create_request.runtime != request.runtime {
                return Err(LogError::JobRuntimeMismatch {
                    job_id: target,
                    expected: existing.create_request.runtime,
                    got: request.runtime,
                });
            }
            if existing.create_request.tenant_id != request.tenant_id {
                return Err(LogError::ResumeTenantMismatch(target));
            }
            if request.expected_incarnation != 0
                && existing.incarnation != request.expected_incarnation
            {
                return Err(LogError::ResumePreconditionFailed {
                    job_id: target,
                    expected_incarnation: request.expected_incarnation,
                    actual_incarnation: existing.incarnation,
                    last_exit_reason: existing.last_exit.map(|e| e.reason),
                });
            }
            // Only a stop is resumed: any other exit is final for this id, and its snapshots
            // start new jobs. A stop is recorded only at state machine version 2, so before
            // that nothing is resumed.
            if !existing
                .last_exit
                .is_some_and(|e| e.reason == ExitReason::Moved)
            {
                return Err(LogError::ResumePreconditionFailed {
                    job_id: target,
                    expected_incarnation: request.expected_incarnation,
                    actual_incarnation: existing.incarnation,
                    last_exit_reason: existing.last_exit.map(|e| e.reason),
                });
            }
            if request.manifest_digest == [0; 32] {
                return Err(LogError::ResumeMissingManifest(target));
            }
            target
        }
    };

    let next_index = log_index
        .checked_add(1)
        .ok_or(LogError::CounterOverflow("log_index"))?;
    Ok(ValidatedCreate::Commit {
        assigned_job_id,
        next_index,
    })
}

fn validate_placement_against<'a, J>(
    shard_id: ShardId,
    current_term: LeaderTerm,
    log_index: u64,
    job_get: J,
    leader_term: LeaderTerm,
    record: PlacementRecord,
) -> Result<u64, LogError>
where
    J: Fn(u64) -> Option<&'a JobEntry>,
{
    check_leader_term_against(current_term, leader_term)?;
    if !is_supported_record_version(record.record_version) {
        return Err(LogError::Wire(WireError::UnsupportedVersion(
            record.record_version,
        )));
    }
    if record.job_id.shard != shard_id {
        return Err(LogError::WrongShard {
            expected: shard_id,
            got: record.job_id.shard,
        });
    }

    let entry = job_get(record.job_id.sequence).ok_or(LogError::JobNotFound(record.job_id))?;
    if !entry.state.is_live() {
        return Err(LogError::JobNotLive(record.job_id));
    }

    match record.kind {
        PlacementKind::Assigned => {
            if let Some(intent) = entry.open_move_intent {
                if record.worker_id != intent.worker_id
                    || record.attempt != intent.attempt
                    || record.epoch != intent.epoch
                {
                    return Err(LogError::MoveIntentMismatch {
                        job_id: record.job_id,
                        expected_worker: intent.worker_id,
                        expected_attempt: intent.attempt,
                        expected_epoch: intent.epoch,
                        got_worker: record.worker_id,
                        got_attempt: record.attempt,
                        got_epoch: record.epoch,
                    });
                }
            } else {
                if record.epoch < entry.next_epoch {
                    return Err(LogError::StalePlacementEpoch {
                        job_id: record.job_id,
                        expected_min: entry.next_epoch,
                        got: record.epoch,
                    });
                }
                record
                    .epoch
                    .0
                    .checked_add(1)
                    .ok_or(LogError::CounterOverflow("placement_epoch"))?;
            }
        }
        PlacementKind::MoveIntent => {
            if entry.current_placement.is_none() {
                return Err(LogError::JobNotPlaced(record.job_id));
            }
            if let Some(open) = entry.open_move_intent {
                return Err(LogError::MoveIntentAlreadyOpen {
                    job_id: record.job_id,
                    open_epoch: open.epoch,
                });
            }
            if record.epoch < entry.next_epoch {
                return Err(LogError::StalePlacementEpoch {
                    job_id: record.job_id,
                    expected_min: entry.next_epoch,
                    got: record.epoch,
                });
            }
            record
                .epoch
                .0
                .checked_add(1)
                .ok_or(LogError::CounterOverflow("placement_epoch"))?;
        }
        PlacementKind::MoveAborted => {
            let Some(intent) = entry.open_move_intent else {
                return Err(LogError::NoOpenMoveIntent(record.job_id));
            };
            if record.worker_id != intent.worker_id
                || record.attempt != intent.attempt
                || record.epoch != intent.epoch
            {
                return Err(LogError::MoveIntentMismatch {
                    job_id: record.job_id,
                    expected_worker: intent.worker_id,
                    expected_attempt: intent.attempt,
                    expected_epoch: intent.epoch,
                    got_worker: record.worker_id,
                    got_attempt: record.attempt,
                    got_epoch: record.epoch,
                });
            }
        }
    }

    log_index
        .checked_add(1)
        .ok_or(LogError::CounterOverflow("log_index"))
}

fn apply_exit_to_entry(
    entry: &mut JobEntry,
    log_index: u64,
    record: ExitRecord,
    result: Option<BlobId>,
) -> Option<(TenantId, Digest)> {
    entry.state = JobState::Exited;
    entry.current_placement = None;
    if entry.exit_count == 0 {
        entry.total_exits = entry.total_exits.saturating_add(1);
    }
    entry.last_exit = Some(record);
    let mut new_owner = None;
    if entry.create_request.kind != JobKind::ImageBuild {
        entry.result = None;
        if record.reason == ExitReason::Moved
            && let Some(blob) = result
        {
            entry.last_snapshot = Some(blob.digest);
            entry.last_snapshot_incarnation = entry.incarnation;
            new_owner = Some((entry.create_request.tenant_id, blob.digest));
        }
    } else {
        entry.result = result;
    }
    entry.exit_count = 1;
    entry.updated_log_index = log_index;
    new_owner
}

#[allow(clippy::too_many_arguments)]
fn validate_exit_against<'a, J>(
    shard_id: ShardId,
    current_term: LeaderTerm,
    state_machine_version: ShardStateMachineVersion,
    log_index: u64,
    job_get: J,
    leader_term: LeaderTerm,
    record: ExitRecord,
    result: Option<BlobId>,
) -> Result<ValidatedExit, LogError>
where
    J: Fn(u64) -> Option<&'a JobEntry>,
{
    check_leader_term_against(current_term, leader_term)?;
    if !is_supported_record_version(record.record_version) {
        return Err(LogError::Wire(WireError::UnsupportedVersion(
            record.record_version,
        )));
    }
    if record.job_id.shard != shard_id {
        return Err(LogError::WrongShard {
            expected: shard_id,
            got: record.job_id.shard,
        });
    }

    let entry = job_get(record.job_id.sequence).ok_or(LogError::JobNotFound(record.job_id))?;

    let got = (record.worker_id, record.attempt, record.epoch);

    if entry.state == JobState::Exited {
        let prev = entry
            .last_exit
            .expect("exited job always carries last_exit");
        let expected = (prev.worker_id, prev.attempt, prev.epoch);
        if got != expected {
            return Err(LogError::StaleExit {
                job_id: record.job_id,
                expected: Some(expected),
                got,
            });
        }
        // A stopped job (last exit `Moved`) is cancelled by a terminal exit for the
        // same placement; everything else for that placement is a retry, whatever
        // result it carries, and leaves state unchanged.
        if prev.reason != ExitReason::Moved || record.reason == ExitReason::Moved {
            return Ok(ValidatedExit::Immediate(ExitOutcome::Deduplicated {
                record: prev,
                exit_count: entry.exit_count,
            }));
        }
        validate_exit_result_for(entry.create_request.kind, record.reason, result)
            .map_err(|err| err.into_log_error(record.job_id))?;
        let next_index = log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;
        return Ok(ValidatedExit::Commit { next_index });
    }

    let Some(cur) = entry.current_placement else {
        return Err(LogError::StaleExit {
            job_id: record.job_id,
            expected: None,
            got,
        });
    };
    let expected = (cur.worker_id, cur.attempt, cur.epoch);
    if got != expected {
        return Err(LogError::StaleExit {
            job_id: record.job_id,
            expected: Some(expected),
            got,
        });
    }

    validate_exit_result_for(entry.create_request.kind, record.reason, result)
        .map_err(|err| err.into_log_error(record.job_id))?;

    // `Moved` with a move intent open is the source of a live move: the target's
    // placement follows. Without one it is a stop (requires SM v2): the job is left
    // stopped, resumable. At SM v1, every `Moved` exit is non-terminal to match
    // pre-#355 replicas bit-for-bit.
    if record.reason == ExitReason::Moved
        && (entry.open_move_intent.is_some() || state_machine_version < SHARD_SM_VERSION_V2)
    {
        return Ok(ValidatedExit::Immediate(ExitOutcome::NonTerminalMoved {
            record,
        }));
    }

    let next_index = log_index
        .checked_add(1)
        .ok_or(LogError::CounterOverflow("log_index"))?;
    Ok(ValidatedExit::Commit { next_index })
}

/// Overlay for staging a group-commit batch of writes against an immutable [`ShardLog`]
/// without mutating committed state before WAL persistence completes.
pub(crate) struct StagedBatch<'a> {
    log: &'a ShardLog,
    next_sequence: u64,
    log_index: u64,
    dedup: HashMap<RequestId, DedupEntry, FastBuildHasher>,
    jobs: HashMap<u64, JobEntry, FastBuildHasher>,
    records: Vec<WalRecord>,
}

impl<'a> StagedBatch<'a> {
    pub(crate) fn new(log: &'a ShardLog) -> Self {
        Self {
            log,
            next_sequence: log.next_sequence,
            log_index: log.log_index,
            dedup: HashMap::with_hasher(FastBuildHasher::new()),
            jobs: HashMap::with_hasher(FastBuildHasher::new()),
            records: Vec::new(),
        }
    }

    pub(crate) fn has_records(&self) -> bool {
        !self.records.is_empty()
    }

    pub(crate) fn into_records(self) -> Vec<WalRecord> {
        self.records
    }

    /// Stage a create or resume; returns `(outcome, produced_wal_record)`.
    pub(crate) fn stage_create(
        &mut self,
        leader_term: Option<LeaderTerm>,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<(CreateOutcome, bool), LogError> {
        let term = leader_term.unwrap_or(self.log.leader_term);
        let validated = validate_create_against(
            self.log.shard_id,
            self.log.leader_term,
            self.log.state_machine_version,
            self.next_sequence,
            self.log_index,
            |req_id| {
                self.dedup
                    .get(req_id)
                    .or_else(|| self.log.dedup.get(req_id))
                    .copied()
            },
            |seq| self.jobs.get(&seq).or_else(|| self.log.jobs.get(&seq)),
            term,
            request,
            now_unix_ms,
        )?;
        let (assigned_job_id, next_index) = match validated {
            ValidatedCreate::Deduplicated(outcome) => return Ok((outcome, false)),
            ValidatedCreate::Commit {
                assigned_job_id,
                next_index,
            } => (assigned_job_id, next_index),
        };

        self.log_index = next_index;
        self.dedup.insert(
            request.request_id,
            DedupEntry {
                job_id: assigned_job_id,
                deadline_unix_ms: request.deadline_unix_ms,
            },
        );
        match request.flags.mode() {
            CreateMode::Create => {
                self.next_sequence = self.next_sequence.max(assigned_job_id.sequence + 1);
                self.jobs.insert(
                    assigned_job_id.sequence,
                    JobEntry {
                        job_id: assigned_job_id,
                        create_request: request,
                        state: JobState::Pending,
                        current_placement: None,
                        open_move_intent: None,
                        next_epoch: PlacementEpoch(1),
                        last_exit: None,
                        exit_count: 0,
                        total_exits: 0,
                        incarnation: 1,
                        created_log_index: next_index,
                        updated_log_index: next_index,
                        last_snapshot: None,
                        last_snapshot_incarnation: 0,
                        result: None,
                    },
                );
            }
            CreateMode::Resume => {
                let seq = assigned_job_id.sequence;
                let entry = self.jobs.entry(seq).or_insert_with(|| {
                    self.log
                        .jobs
                        .get(&seq)
                        .expect("validated job exists")
                        .clone()
                });
                entry.create_request = resumed_record(&entry.create_request, request);
                entry.state = JobState::Pending;
                entry.current_placement = None;
                entry.open_move_intent = None;
                entry.last_exit = None;
                entry.result = None;
                entry.exit_count = 0;
                entry.incarnation = entry.incarnation.saturating_add(1);
                entry.updated_log_index = next_index;
            }
        }

        self.records.push(WalRecord {
            log_index: next_index,
            payload: WalPayload::Create {
                assigned_job_id,
                request,
            },
        });
        Ok((
            CreateOutcome {
                job_id: assigned_job_id,
                deduplicated: false,
                log_index: next_index,
            },
            true,
        ))
    }

    /// Stage a placement; returns `(outcome, true)` when valid.
    pub(crate) fn stage_placement(
        &mut self,
        leader_term: LeaderTerm,
        record: PlacementRecord,
    ) -> Result<(PlacementOutcome, bool), LogError> {
        let next_index = validate_placement_against(
            self.log.shard_id,
            self.log.leader_term,
            self.log_index,
            |seq| self.jobs.get(&seq).or_else(|| self.log.jobs.get(&seq)),
            leader_term,
            record,
        )?;

        self.log_index = next_index;
        let seq = record.job_id.sequence;
        let entry = self.jobs.entry(seq).or_insert_with(|| {
            self.log
                .jobs
                .get(&seq)
                .expect("validated job exists")
                .clone()
        });
        entry.updated_log_index = next_index;
        match record.kind {
            PlacementKind::Assigned => {
                if entry.open_move_intent.take().is_none() {
                    entry.next_epoch = PlacementEpoch(record.epoch.0 + 1);
                }
                entry.current_placement = Some(record);
                entry.state = JobState::Placed;
            }
            PlacementKind::MoveIntent => {
                entry.open_move_intent = Some(record);
                entry.next_epoch = PlacementEpoch(record.epoch.0 + 1);
            }
            PlacementKind::MoveAborted => {
                entry.open_move_intent = None;
            }
        }
        let next_epoch = entry.next_epoch;

        self.records.push(WalRecord {
            log_index: next_index,
            payload: WalPayload::Placement(record),
        });
        Ok((
            PlacementOutcome {
                record,
                next_epoch,
                log_index: next_index,
            },
            true,
        ))
    }

    /// Stage an exit; returns `(outcome, produced_wal_record)`.
    pub(crate) fn stage_exit_with_result(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
        result: Option<BlobId>,
    ) -> Result<(ExitOutcome, bool), LogError> {
        let next_index = match validate_exit_against(
            self.log.shard_id,
            self.log.leader_term,
            self.log.state_machine_version,
            self.log_index,
            |seq| self.jobs.get(&seq).or_else(|| self.log.jobs.get(&seq)),
            leader_term,
            record,
            result,
        )? {
            ValidatedExit::Immediate(outcome) => return Ok((outcome, false)),
            ValidatedExit::Commit { next_index } => next_index,
        };

        self.log_index = next_index;
        let seq = record.job_id.sequence;
        let entry = self.jobs.entry(seq).or_insert_with(|| {
            self.log
                .jobs
                .get(&seq)
                .expect("validated job exists")
                .clone()
        });
        entry.open_move_intent = None;
        let _ = apply_exit_to_entry(entry, next_index, record, result);

        self.records.push(WalRecord {
            log_index: next_index,
            payload: WalPayload::Exit { record, result },
        });
        Ok((
            ExitOutcome::Recorded {
                record,
                exit_count: 1,
                log_index: next_index,
            },
            true,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type ExitResultCase = (
        &'static str,
        JobKind,
        ExitReason,
        Option<BlobId>,
        Result<(), ExitResultError>,
    );

    fn exit_result_cases() -> Vec<ExitResultCase> {
        let valid = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [0x11; 32]);
        let zero_id = BlobId::ZERO;
        let reserved_high = BlobId::new(BlobTag(0x91), [0x22; 32]);
        let reserved_low = BlobId::new(BlobTag(0x11), [0x23; 32]);
        let unknown_alg_zero = BlobId::new(BlobTag(0x80), [0x24; 32]);
        let unknown_alg_nine = BlobId::new(BlobTag(9), [0x25; 32]);
        let unknown_alg_index = BlobId::new(BlobTag(0x89), [0x26; 32]);
        let data_class = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            [0x27; 32],
        );
        let zero_digest = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [0u8; 32]);

        vec![
            (
                "sandbox moved none",
                JobKind::Sandbox,
                ExitReason::Moved,
                None,
                Ok(()),
            ),
            (
                "sandbox killed none",
                JobKind::Sandbox,
                ExitReason::Killed,
                None,
                Ok(()),
            ),
            (
                "sandbox exited none",
                JobKind::Sandbox,
                ExitReason::Exited,
                None,
                Ok(()),
            ),
            (
                "image build exited none",
                JobKind::ImageBuild,
                ExitReason::Exited,
                None,
                Ok(()),
            ),
            (
                "sandbox moved valid",
                JobKind::Sandbox,
                ExitReason::Moved,
                Some(valid),
                Ok(()),
            ),
            (
                "function moved valid",
                JobKind::Function,
                ExitReason::Moved,
                Some(valid),
                Ok(()),
            ),
            (
                "workflow moved valid",
                JobKind::Workflow,
                ExitReason::Moved,
                Some(valid),
                Ok(()),
            ),
            (
                "image build exited valid",
                JobKind::ImageBuild,
                ExitReason::Exited,
                Some(valid),
                Ok(()),
            ),
            (
                "image build killed valid",
                JobKind::ImageBuild,
                ExitReason::Killed,
                Some(valid),
                Ok(()),
            ),
            (
                "image build failed valid",
                JobKind::ImageBuild,
                ExitReason::Failed,
                Some(valid),
                Ok(()),
            ),
            (
                "image build signaled valid",
                JobKind::ImageBuild,
                ExitReason::Signaled,
                Some(valid),
                Ok(()),
            ),
            (
                "image build moved valid",
                JobKind::ImageBuild,
                ExitReason::Moved,
                Some(valid),
                Ok(()),
            ),
            (
                "sandbox exited valid rejected",
                JobKind::Sandbox,
                ExitReason::Exited,
                Some(valid),
                Err(ExitResultError::Unexpected {
                    kind: JobKind::Sandbox,
                    reason: ExitReason::Exited,
                }),
            ),
            (
                "sandbox killed valid rejected",
                JobKind::Sandbox,
                ExitReason::Killed,
                Some(valid),
                Err(ExitResultError::Unexpected {
                    kind: JobKind::Sandbox,
                    reason: ExitReason::Killed,
                }),
            ),
            (
                "sandbox failed valid rejected",
                JobKind::Sandbox,
                ExitReason::Failed,
                Some(valid),
                Err(ExitResultError::Unexpected {
                    kind: JobKind::Sandbox,
                    reason: ExitReason::Failed,
                }),
            ),
            (
                "sandbox signaled valid rejected",
                JobKind::Sandbox,
                ExitReason::Signaled,
                Some(valid),
                Err(ExitResultError::Unexpected {
                    kind: JobKind::Sandbox,
                    reason: ExitReason::Signaled,
                }),
            ),
            (
                "function killed valid rejected",
                JobKind::Function,
                ExitReason::Killed,
                Some(valid),
                Err(ExitResultError::Unexpected {
                    kind: JobKind::Function,
                    reason: ExitReason::Killed,
                }),
            ),
            (
                "workflow failed valid rejected",
                JobKind::Workflow,
                ExitReason::Failed,
                Some(valid),
                Err(ExitResultError::Unexpected {
                    kind: JobKind::Workflow,
                    reason: ExitReason::Failed,
                }),
            ),
            (
                "zero id on sandbox moved",
                JobKind::Sandbox,
                ExitReason::Moved,
                Some(zero_id),
                Err(ExitResultError::Wire(WireError::InvalidField(
                    "exit.result must be non-zero",
                ))),
            ),
            (
                "zero id on image build",
                JobKind::ImageBuild,
                ExitReason::Exited,
                Some(zero_id),
                Err(ExitResultError::Wire(WireError::InvalidField(
                    "exit.result must be non-zero",
                ))),
            ),
            (
                "reserved bits 0x91 on sandbox moved",
                JobKind::Sandbox,
                ExitReason::Moved,
                Some(reserved_high),
                Err(ExitResultError::Wire(WireError::NonZeroReserved(
                    "blob_tag",
                ))),
            ),
            (
                "reserved bits 0x11 on image build",
                JobKind::ImageBuild,
                ExitReason::Exited,
                Some(reserved_low),
                Err(ExitResultError::Wire(WireError::NonZeroReserved(
                    "blob_tag",
                ))),
            ),
            (
                "unknown algorithm 0 on sandbox moved",
                JobKind::Sandbox,
                ExitReason::Moved,
                Some(unknown_alg_zero),
                Err(ExitResultError::Wire(WireError::InvalidDiscriminant {
                    field: "blob_tag.algorithm",
                    value: 0,
                })),
            ),
            (
                "unknown algorithm 9 on sandbox moved",
                JobKind::Sandbox,
                ExitReason::Moved,
                Some(unknown_alg_nine),
                Err(ExitResultError::Wire(WireError::InvalidDiscriminant {
                    field: "blob_tag.algorithm",
                    value: 9,
                })),
            ),
            (
                "unknown algorithm 9 with index bit on image build",
                JobKind::ImageBuild,
                ExitReason::Exited,
                Some(unknown_alg_index),
                Err(ExitResultError::Wire(WireError::InvalidDiscriminant {
                    field: "blob_tag.algorithm",
                    value: 9,
                })),
            ),
            (
                "wrong class (data) on sandbox moved",
                JobKind::Sandbox,
                ExitReason::Moved,
                Some(data_class),
                Err(ExitResultError::Wire(WireError::InvalidField(
                    "exit.result must be a sha256 index blob",
                ))),
            ),
            (
                "wrong class (data) on image build",
                JobKind::ImageBuild,
                ExitReason::Exited,
                Some(data_class),
                Err(ExitResultError::Wire(WireError::InvalidField(
                    "exit.result must be a sha256 index blob",
                ))),
            ),
            (
                "zero digest on sandbox moved",
                JobKind::Sandbox,
                ExitReason::Moved,
                Some(zero_digest),
                Err(ExitResultError::Wire(WireError::InvalidField(
                    "exit.result digest must be non-zero",
                ))),
            ),
            (
                "zero digest on image build",
                JobKind::ImageBuild,
                ExitReason::Exited,
                Some(zero_digest),
                Err(ExitResultError::Wire(WireError::InvalidField(
                    "exit.result digest must be non-zero",
                ))),
            ),
        ]
    }

    fn test_create_request(kind: JobKind, seed: u8) -> JobCreateRequest {
        JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: SNAPSHOT_MANIFEST_BLOB_TAG,
            kind,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: 1,
            request_id: [seed; 16],
            manifest_digest: [0u8; 32],
            spec_digest: [0xaa; 32],
            cpu_millis: 500,
            memory_mib: 256,
            deadline_unix_ms: 60_000,
            flags: rvisor_protocol::CreateFlags::new(
                CreateMode::Create,
                rvisor_protocol::JobTier::OnDemand,
                rvisor_protocol::PreemptionOutcome::Terminate,
                false,
            ),
            policy_id: 0,
            affinity_hint: rvisor_protocol::AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        }
    }

    fn check_private_network_sequence_limit(
        append: impl Fn(&mut ShardLog, JobCreateRequest) -> Result<CreateOutcome, LogError>,
    ) {
        let term = LeaderTerm(1);
        let mut log = ShardLog::in_memory(3, term);
        let limit = 1 << JobId::PRIVATE_NETWORK_SEQUENCE_BITS;
        log.next_sequence = limit - 1;
        let create = test_create_request(JobKind::Sandbox, 1);
        let job_id = append(&mut log, create).unwrap().job_id;
        assert_eq!(job_id, JobId::new(3, limit - 1));
        let before = log.encode_snapshot().unwrap();
        let refused = test_create_request(JobKind::Sandbox, 2);
        assert!(matches!(
            append(&mut log, refused),
            Err(LogError::CounterOverflow("job_sequence"))
        ));
        assert_eq!(log.encode_snapshot().unwrap(), before);
        assert!(append(&mut log, create).unwrap().deduplicated);

        log.append_placement(
            term,
            PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        )
        .unwrap();
        log.append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: ExitReason::Moved,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
        let mut resume = refused;
        resume.flags = rvisor_protocol::CreateFlags::new(
            CreateMode::Resume,
            rvisor_protocol::JobTier::OnDemand,
            rvisor_protocol::PreemptionOutcome::Move,
            false,
        );
        resume.job_id = job_id;
        resume.manifest_digest = [1; 32];
        let resumed = append(&mut log, resume).unwrap();
        assert_eq!(resumed.job_id, job_id);
        assert!(!resumed.deduplicated);
        assert_eq!(log.next_sequence(), limit);

        log.next_sequence = limit + 1;
        assert!(matches!(
            append(&mut log, test_create_request(JobKind::Sandbox, 3)),
            Err(LogError::CounterOverflow("job_sequence"))
        ));
    }

    #[test]
    fn solo_private_network_sequence_limit() {
        check_private_network_sequence_limit(|log, req| {
            log.append_create(LeaderTerm(1), req, 3_000)
        });
    }

    #[test]
    fn replicated_private_network_sequence_limit() {
        check_private_network_sequence_limit(|log, req| {
            log.append_validated_create_in_memory(req, 3_000)
        });
    }

    #[test]
    fn validate_exit_result_for_covers_every_case() {
        let cases = exit_result_cases();

        for (idx, (name, kind, reason, result, expected)) in cases.iter().enumerate() {
            assert_eq!(
                validate_exit_result_for(*kind, *reason, *result),
                *expected,
                "case {idx} ({name})"
            );

            // 1. Verify ShardLog::append_exit_with_result agrees on every first exit.
            let term = LeaderTerm(1);
            let mut log = ShardLog::in_memory(0, term);
            let job_id = log
                .append_create(term, test_create_request(*kind, idx as u8 + 1), 1_000)
                .unwrap()
                .job_id;
            log.append_placement(
                term,
                PlacementRecord::assigned(
                    job_id,
                    10,
                    Attempt(1),
                    PlacementEpoch(1),
                    1,
                    1_001,
                    1_000,
                ),
            )
            .unwrap();
            let exit = ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                reason: *reason,
                exited_at_unix_ms: 1_002,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            let log_res = log.append_exit_with_result(term, exit, *result);
            match expected {
                Ok(()) => assert!(
                    log_res.is_ok(),
                    "first exit case {idx} ({name}): {log_res:?}"
                ),
                Err(exp_err) => {
                    let err =
                        log_res.expect_err(&format!("first exit case {idx} ({name}) should fail"));
                    assert_eq!(
                        err.to_string(),
                        exp_err.clone().into_log_error(job_id).to_string(),
                        "first exit case {idx} ({name})"
                    );
                }
            }

            // 2. Verify a terminal exit cancelling a stop (Moved -> non-Moved) agrees with the predicate.
            if *reason != ExitReason::Moved {
                let mut stop_log = ShardLog::in_memory(0, term);
                let stop_job = stop_log
                    .append_create(term, test_create_request(*kind, idx as u8 + 101), 1_000)
                    .unwrap()
                    .job_id;
                stop_log
                    .append_placement(
                        term,
                        PlacementRecord::assigned(
                            stop_job,
                            10,
                            Attempt(1),
                            PlacementEpoch(1),
                            1,
                            1_001,
                            1_000,
                        ),
                    )
                    .unwrap();
                let stop_exit = ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: stop_job,
                    worker_id: 10,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    reason: ExitReason::Moved,
                    exited_at_unix_ms: 1_002,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                stop_log
                    .append_exit_with_result(term, stop_exit, None)
                    .unwrap();
                let idx_after_stop = stop_log.log_index();

                let cancel_exit = ExitRecord {
                    reason: *reason,
                    exited_at_unix_ms: 1_003,
                    ..stop_exit
                };
                let cancel_res = stop_log.append_exit_with_result(term, cancel_exit, *result);
                match expected {
                    Ok(()) => assert!(
                        matches!(cancel_res, Ok(ExitOutcome::Recorded { .. })),
                        "stop-cancel case {idx} ({name}): {cancel_res:?}"
                    ),
                    Err(exp_err) => {
                        let err = cancel_res
                            .expect_err(&format!("stop-cancel case {idx} ({name}) should fail"));
                        assert_eq!(
                            err.to_string(),
                            exp_err.clone().into_log_error(stop_job).to_string(),
                            "stop-cancel case {idx} ({name})"
                        );
                        assert_eq!(stop_log.log_index(), idx_after_stop);
                        assert_eq!(stop_log.job(stop_job).unwrap().last_exit, Some(stop_exit));
                    }
                }
            }
        }
    }

    #[test]
    fn repeat_exit_is_deduplicated_whatever_the_result() {
        let cases = exit_result_cases();
        let term = LeaderTerm(1);

        for (idx, (name, kind, reason, result, _expected)) in cases.iter().enumerate() {
            let mut log = ShardLog::in_memory(0, term);
            let job_id = log
                .append_create(term, test_create_request(*kind, idx as u8 + 1), 1_000)
                .unwrap()
                .job_id;
            log.append_placement(
                term,
                PlacementRecord::assigned(
                    job_id,
                    10,
                    Attempt(1),
                    PlacementEpoch(1),
                    1,
                    1_001,
                    1_000,
                ),
            )
            .unwrap();
            let first = ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                worker_id: 10,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: -9,
                reason: ExitReason::Killed,
                exited_at_unix_ms: 1_002,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            assert!(matches!(
                log.append_exit_with_result(term, first, None).unwrap(),
                ExitOutcome::Recorded { .. }
            ));
            let idx_after_first = log.log_index();

            let repeat = ExitRecord {
                reason: *reason,
                exit_code: 0,
                exited_at_unix_ms: 1_003,
                ..first
            };
            assert_eq!(
                log.append_exit_with_result(term, repeat, *result)
                    .unwrap_or_else(|e| {
                        panic!("repeat case {idx} ({name}) must deduplicate, got {e:?}")
                    }),
                ExitOutcome::Deduplicated {
                    record: first,
                    exit_count: 1,
                },
                "repeat case {idx} ({name})"
            );
            assert_eq!(log.log_index(), idx_after_first);
            let entry = log.job(job_id).unwrap();
            assert_eq!(entry.last_exit, Some(first));
            assert_eq!(entry.result, None);
        }
    }

    #[test]
    fn validate_non_terminal_moved_exit_deduplicates_repeat_and_validates_live() {
        let term = LeaderTerm(1);
        let mut log = ShardLog::in_memory_with_version(0, term, SHARD_SM_VERSION_V1);
        let job_id = log
            .append_create(term, test_create_request(JobKind::Sandbox, 77), 1_000)
            .unwrap()
            .job_id;
        log.append_placement(
            term,
            PlacementRecord::assigned(job_id, 10, Attempt(1), PlacementEpoch(1), 1, 1_001, 1_000),
        )
        .unwrap();

        let moved = ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            worker_id: 10,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            reason: ExitReason::Moved,
            exited_at_unix_ms: 1_002,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let wrong_class = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            [0x77; 32],
        );
        let valid = BlobId::new(SNAPSHOT_MANIFEST_BLOB_TAG, [0x78; 32]);

        // Live SM v1 Moved still validates result.
        assert!(matches!(
            log.validate_non_terminal_moved_exit(moved, Some(wrong_class)),
            Err(LogError::Wire(WireError::InvalidField(_)))
        ));
        assert_eq!(
            log.validate_non_terminal_moved_exit(moved, Some(valid))
                .unwrap(),
            ExitOutcome::NonTerminalMoved { record: moved }
        );

        // Once exited, a repeat Moved carrying an unusable result deduplicates.
        let killed = ExitRecord {
            reason: ExitReason::Killed,
            exit_code: -9,
            exited_at_unix_ms: 1_003,
            ..moved
        };
        log.append_exit_with_result(term, killed, None).unwrap();
        assert_eq!(
            log.validate_non_terminal_moved_exit(moved, Some(wrong_class))
                .unwrap(),
            ExitOutcome::Deduplicated {
                record: killed,
                exit_count: 1,
            }
        );
    }
}
