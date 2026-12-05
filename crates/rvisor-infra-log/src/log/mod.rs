//! Single-node shard request log state machine (`ShardLog`).
//!
//! Stores fixed-layout, versioned `rvisor-protocol` create, placement, and exit records,
//! assigns globally unique 80-bit [`JobId`]s from a shard-local monotonic counter,
//! maintains deadline-bounded `RequestId` idempotency across compaction, enforces
//! `LeaderTerm` fencing, tracks two-phase move epochs, and provides O(1) live placement
//! lookups.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, CreateMode, Digest, ExitReason, ExitRecord, HashAlgorithm,
    JobCreateRequest, JobId, JobKind, LeaderTerm, PlacementEpoch, PlacementRecord, ProjectId,
    RequestId, ShardId, WireError,
};

use crate::error::{ExitResultError, LogError};
use crate::util::{FastBuildHasher, stable_route_hash};
use crate::wal::{SyncMode, WalStorage};

const DEFAULT_WAL_BUFFER_BYTES: usize = 64 * 1024;
const SNAPSHOT_HEADER_LEN: usize = 24;

/// State-machine version of a shard request log.
///
/// Only [`CURRENT_SHARD_SM_VERSION`] ([`SHARD_SM_VERSION_V2`]) is supported.
pub type ShardStateMachineVersion = u16;

/// Current shard state-machine version (stop exits on `ExitReason::Moved` without move intent
/// and `RecordManifestOwner`).
pub const SHARD_SM_VERSION_V2: ShardStateMachineVersion = 2;

/// Highest (and sole supported) shard state-machine version for this build.
pub const CURRENT_SHARD_SM_VERSION: ShardStateMachineVersion = SHARD_SM_VERSION_V2;

/// Captured Vivid snapshot compatibility metadata (`#2156`): the optional curated CPU generation
/// tag baked into the VM config (`--cpu-tag`) and the exact fail-closed `machine_view_digest`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VividSnapshotView {
    pub cpu_tag: Option<String>,
    pub machine_view_digest: Digest,
}

/// Advertised state-machine version capabilities of a shard log replica or Raft group.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ShardCapabilities {
    /// Highest state-machine version supported by this replica's binary.
    pub supported_version: ShardStateMachineVersion,
    /// The state-machine version this replica runs at.
    pub effective_version: ShardStateMachineVersion,
}

impl ShardCapabilities {
    /// Capabilities advertised by this build.
    pub const CURRENT: Self = Self {
        supported_version: CURRENT_SHARD_SM_VERSION,
        effective_version: CURRENT_SHARD_SM_VERSION,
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
    manifest_owners: BTreeSet<(ProjectId, Digest)>,
    /// In-memory `JobGroup` membership and fate-sharing registry (`#2901`).
    groups: JobGroupRegistry,
    /// Durable mapping of Vivid snapshot manifest digest -> captured CPU generation tag and
    /// fail-closed host machine view digest (`#2156`).
    snapshot_vivid_views: BTreeMap<Digest, VividSnapshotView>,
    wal: Option<WalStorage>,
}

impl ShardLog {
    /// Create a fresh in-memory shard log with no disk backing.
    pub fn in_memory(shard_id: ShardId, initial_leader_term: LeaderTerm) -> Self {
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
            groups: JobGroupRegistry::new(),
            snapshot_vivid_views: BTreeMap::new(),
            wal: None,
        }
    }

    /// Create a fresh in-memory shard log at [`CURRENT_SHARD_SM_VERSION`].
    ///
    /// Panics if `state_machine_version != CURRENT_SHARD_SM_VERSION`.
    pub fn in_memory_with_version(
        shard_id: ShardId,
        initial_leader_term: LeaderTerm,
        state_machine_version: ShardStateMachineVersion,
    ) -> Self {
        assert_eq!(
            state_machine_version, CURRENT_SHARD_SM_VERSION,
            "unsupported shard state-machine version {state_machine_version} (only v{CURRENT_SHARD_SM_VERSION} is supported)"
        );
        Self::in_memory(shard_id, initial_leader_term)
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
        let Some(dir) = config.state_dir else {
            return Ok(Self::in_memory(config.shard_id, config.initial_leader_term));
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
                let recovered = Self::from_snapshot(&bytes)?;
                if recovered.shard_id != config.shard_id {
                    return Err(LogError::WrongShard {
                        expected: config.shard_id,
                        got: recovered.shard_id,
                    });
                }
                recovered
            }
            None => Self::in_memory(config.shard_id, loaded.wal_initial_term),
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
}

mod gang;
mod mutations;
mod queries;
mod snapshot;
mod staged;

pub use gang::{JobGroupMemberStatus, JobGroupRegistry, JobGroupState};
pub(crate) use staged::StagedBatch;

#[cfg(test)]
mod tests;
