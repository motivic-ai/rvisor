//! Single-node shard request log state machine (`ShardLog`).
//!
//! Stores fixed-layout, versioned `rvisor-protocol` create, placement, and exit records,
//! assigns globally unique 80-bit [`JobId`]s from a shard-local monotonic counter,
//! maintains deadline-bounded `RequestId` idempotency across compaction, enforces
//! `LeaderTerm` fencing, tracks two-phase move epochs, and provides O(1) live placement
//! lookups.

use std::collections::HashMap;
use std::path::PathBuf;

use rvisor_protocol::{
    Attempt, CreateMode, ExitReason, ExitRecord, JobCreateRequest, JobId, LeaderTerm,
    PlacementEpoch, PlacementKind, PlacementRecord, RECORD_VERSION, RequestId, ShardId, WireError,
    WorkerId, is_supported_version,
};

use crate::error::LogError;
use crate::util::{FastBuildHasher, crc32, stable_route_hash};
use crate::wal::{
    SNAPSHOT_FORMAT_VERSION, SNAPSHOT_MAGIC, SyncMode, WalPayload, WalRecord, WalStorage,
};

const DEFAULT_WAL_BUFFER_BYTES: usize = 64 * 1024;
const SNAPSHOT_HEADER_LEN: usize = 24;

/// Lifecycle state of a sandbox tracked by the shard log and control-plane RPC.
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
    /// Returns `true` if the sandbox has not terminally exited.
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
                field: "sandbox_state",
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

/// Materialized per-sandbox state maintained by [`ShardLog`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobEntry {
    pub job_id: JobId,
    /// Most recent create or resume request committed for this sandbox.
    pub create_request: JobCreateRequest,
    pub state: JobState,
    /// Authoritative current placement (always `PlacementKind::Assigned` while live and placed).
    pub current_placement: Option<PlacementRecord>,
    /// Open two-phase move intent reserving `epoch` on a target worker without altering
    /// `current_placement`.
    pub open_move_intent: Option<PlacementRecord>,
    /// Next unallocated [`PlacementEpoch`] for this sandbox (starts at `1`, never reused).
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
    /// Non-terminal [`ExitReason::Moved`] accepted for current placement; sandbox stays live.
    NonTerminalMoved { record: ExitRecord },
}

/// Active manifest/spec blob roots for a live job (consumed by `rvisor-infra-registry` GC mark).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LiveJobRoot {
    pub job_id: JobId,
    pub manifest_blob: Option<rvisor_protocol::BlobId>,
    pub spec_blob: Option<rvisor_protocol::BlobId>,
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
    jobs: HashMap<u64, JobEntry, FastBuildHasher>,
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
            jobs: HashMap::with_hasher(FastBuildHasher::new()),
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
        for record in loaded.wal_records {
            if record.log_index <= snapshot_index {
                // Already folded into the snapshot (crash between snapshot rename and WAL rotate).
                continue;
            }
            if record.log_index != log.log_index + 1 {
                return Err(LogError::Corruption(format!(
                    "non-contiguous WAL log_index: expected {}, got {}",
                    log.log_index + 1,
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

    /// Return the current committed log index (0 before any mutations).
    #[inline]
    pub fn log_index(&self) -> u64 {
        self.log_index
    }

    /// Return the next shard-local sandbox sequence that will be assigned on create.
    #[inline]
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// O(1) lookup of a sandbox's current live [`PlacementRecord`].
    ///
    /// Returns `None` if the sandbox belongs to a different shard, is unknown,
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

    /// Return manifest and spec blob roots for every currently live job in this shard.
    ///
    /// Consumed by `rvisor-infra-registry` at garbage-collection mark time so
    /// live jobs remain GC roots without per-job registry writes.
    pub fn live_job_roots(&self) -> Vec<LiveJobRoot> {
        let mut roots = Vec::new();
        for entry in self.jobs.values() {
            if !entry.state.is_live() {
                continue;
            }
            let tag = entry.create_request.blob_tag;
            let manifest_blob = if entry.create_request.manifest_digest != [0u8; 32] {
                Some(rvisor_protocol::BlobId::new(
                    tag,
                    entry.create_request.manifest_digest,
                ))
            } else {
                None
            };
            let spec_blob = if entry.create_request.spec_digest != [0u8; 32] {
                Some(rvisor_protocol::BlobId::new(
                    tag,
                    entry.create_request.spec_digest,
                ))
            } else {
                None
            };
            roots.push(LiveJobRoot {
                job_id: entry.job_id,
                manifest_blob,
                spec_blob,
            });
        }
        roots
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

        if let Some(wal) = &mut self.wal {
            wal.append(&WalRecord {
                log_index: next_index,
                payload: WalPayload::TermAdvance(new_term),
            })?;
        }

        let aborted = self.apply_term_advance_committed(next_index, new_term);
        Ok(aborted)
    }

    /// Append a [`JobCreateRequest`] (`CreateMode::Create` or `CreateMode::Resume`).
    ///
    /// - Enforces `leader_term` fencing.
    /// - Deduplicates retries of the same `RequestId` when `now_unix_ms <= deadline_unix_ms`.
    /// - Refuses requests (including retries) when `now_unix_ms > deadline_unix_ms`.
    /// - For `CreateMode::Create`, allocates a monotonic shard-local `JobId { shard, sequence }`
    ///   independent of `log_index`.
    /// - For `CreateMode::Resume`, rejects shard mismatches and already-live jobs, and
    ///   re-activates stopped/exited jobs while preserving `JobId` and `next_epoch`.
    pub fn append_create(
        &mut self,
        leader_term: LeaderTerm,
        request: JobCreateRequest,
        now_unix_ms: u64,
    ) -> Result<CreateOutcome, LogError> {
        self.check_leader_term(leader_term)?;
        validate_create_request(&request)?;

        // Check idempotency map first so retries of an accepted create or resume hit dedup.
        if let Some(&existing) = self.dedup.get(&request.request_id) {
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
            return Ok(CreateOutcome {
                job_id: existing.job_id,
                deduplicated: true,
                log_index: self.log_index,
            });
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
                self.next_sequence
                    .checked_add(1)
                    .ok_or(LogError::CounterOverflow("job_sequence"))?;
                JobId::new(self.shard_id, self.next_sequence)
            }
            CreateMode::Resume => {
                let target = request.job_id;
                if target.shard != self.shard_id {
                    return Err(LogError::WrongShard {
                        expected: self.shard_id,
                        got: target.shard,
                    });
                }
                if target.sequence == 0 {
                    return Err(LogError::InvalidJobId(target));
                }
                target
                    .sequence
                    .checked_add(1)
                    .ok_or(LogError::CounterOverflow("job_sequence"))?;
                if let Some(existing) = self.jobs.get(&target.sequence) {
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
                }
                target
            }
        };

        let next_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;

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
    /// - Enforces `leader_term` fencing and monotonic per-sandbox `PlacementEpoch`.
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
        self.check_leader_term(leader_term)?;
        if !is_supported_version(record.record_version) {
            return Err(LogError::Wire(WireError::UnsupportedVersion(
                record.record_version,
            )));
        }
        if record.job_id.shard != self.shard_id {
            return Err(LogError::WrongShard {
                expected: self.shard_id,
                got: record.job_id.shard,
            });
        }

        let entry = self
            .jobs
            .get(&record.job_id.sequence)
            .ok_or(LogError::JobNotFound(record.job_id))?;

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
                if record.epoch != intent.epoch {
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

        let next_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;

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

    /// Convenience helper to open a two-phase move intent reserving the sandbox's `next_epoch`.
    pub fn begin_move(
        &mut self,
        leader_term: LeaderTerm,
        job_id: JobId,
        target_worker: WorkerId,
        attempt: Attempt,
        network_id: u64,
        egress_block: u64,
    ) -> Result<PlacementRecord, LogError> {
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
        };
        self.append_placement(leader_term, intent).map(|o| o.record)
    }

    /// Convenience helper to commit an open move intent as the new authoritative placement.
    pub fn commit_move(
        &mut self,
        leader_term: LeaderTerm,
        job_id: JobId,
    ) -> Result<PlacementRecord, LogError> {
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

    /// Commit an [`ExitRecord`] for a sandbox.
    ///
    /// - Enforces `leader_term` fencing.
    /// - Accepts an exit ONLY when `(worker_id, attempt, epoch)` matches the sandbox's
    ///   current placement (or matches an already-recorded terminal exit for deduplication).
    /// - [`ExitReason::Moved`] is non-terminal and does not mark the sandbox exited.
    /// - Terminal exits are recorded at most once (`exit_count == 1`); duplicate retries
    ///   return [`ExitOutcome::Deduplicated`] without modifying state or writing WAL.
    pub fn append_exit(
        &mut self,
        leader_term: LeaderTerm,
        record: ExitRecord,
    ) -> Result<ExitOutcome, LogError> {
        self.check_leader_term(leader_term)?;
        if !is_supported_version(record.record_version) {
            return Err(LogError::Wire(WireError::UnsupportedVersion(
                record.record_version,
            )));
        }
        if record.job_id.shard != self.shard_id {
            return Err(LogError::WrongShard {
                expected: self.shard_id,
                got: record.job_id.shard,
            });
        }

        let entry = self
            .jobs
            .get(&record.job_id.sequence)
            .ok_or(LogError::JobNotFound(record.job_id))?;

        let got = (record.worker_id, record.attempt, record.epoch);

        if entry.state == JobState::Exited {
            let prev = entry
                .last_exit
                .expect("exited sandbox always carries last_exit");
            let expected = (prev.worker_id, prev.attempt, prev.epoch);
            if record.reason != ExitReason::Moved && got == expected {
                return Ok(ExitOutcome::Deduplicated {
                    record: prev,
                    exit_count: entry.exit_count,
                });
            }
            return Err(LogError::StaleExit {
                job_id: record.job_id,
                expected: Some(expected),
                got,
            });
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

        if record.reason == ExitReason::Moved {
            return Ok(ExitOutcome::NonTerminalMoved { record });
        }

        let next_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;

        if let Some(wal) = &mut self.wal {
            wal.append(&WalRecord {
                log_index: next_index,
                payload: WalPayload::Exit(record),
            })?;
        }

        self.apply_exit_committed(next_index, record);
        Ok(ExitOutcome::Recorded {
            record,
            exit_count: 1,
            log_index: next_index,
        })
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

    /// Compact the shard log at timestamp `now_unix_ms`.
    ///
    /// Retains every `RequestId` dedup entry where `now_unix_ms <= deadline_unix_ms`,
    /// prunes expired entries (`now_unix_ms > deadline_unix_ms`), and — when file-backed —
    /// atomically writes a compacted snapshot and rotates the WAL.
    pub fn compact(&mut self, now_unix_ms: u64) -> Result<CompactionStats, LogError> {
        let before = self.dedup.len();
        if self.wal.is_some() {
            let snapshot_bytes = self.encode_snapshot_filtered(Some(now_unix_ms))?;
            let term = self.leader_term;
            if let Some(wal) = &mut self.wal {
                wal.write_snapshot_and_rotate(&snapshot_bytes, term)?;
            }
        }
        self.dedup
            .retain(|_, entry| now_unix_ms <= entry.deadline_unix_ms);
        let retained = self.dedup.len();

        Ok(CompactionStats {
            pruned_dedup_entries: before - retained,
            retained_dedup_entries: retained,
            job_count: self.jobs.len(),
            snapshot_log_index: self.log_index,
        })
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
        let payload_len = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let expected_crc = u32::from_le_bytes(bytes[16..20].try_into().unwrap());

        if bytes.len() != SNAPSHOT_HEADER_LEN + payload_len {
            return Err(LogError::Corruption(format!(
                "snapshot payload length mismatch: expected {}, got {}",
                SNAPSHOT_HEADER_LEN + payload_len,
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
        let log_index = cur.get_u64()?;

        let dedup_count = cur.get_u64()? as usize;
        let mut dedup =
            HashMap::with_capacity_and_hasher(dedup_count.min(65_536), FastBuildHasher::new());
        for _ in 0..dedup_count {
            let request_id = cur.get_array::<16>()?;
            let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
            let deadline_unix_ms = cur.get_u64()?;
            dedup.insert(
                request_id,
                DedupEntry {
                    job_id,
                    deadline_unix_ms,
                },
            );
        }

        let job_count = cur.get_u64()? as usize;
        let mut jobs =
            HashMap::with_capacity_and_hasher(job_count.min(65_536), FastBuildHasher::new());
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
                    "snapshot next_sequence ({next_sequence}) <= sandbox sequence ({})",
                    job_id.sequence
                )));
            }
            let state = JobState::from_u8(cur.get_u8()?)?;
            let flags = cur.get_u8()?;
            if flags & !0x07 != 0 {
                return Err(LogError::Corruption(
                    "unknown sandbox flags bits in snapshot".into(),
                ));
            }
            let next_epoch = PlacementEpoch(cur.get_u64()?);
            let exit_count = cur.get_u64()?;
            let total_exits = cur.get_u64()?;
            let incarnation = cur.get_u64()?;
            let created_log_index = cur.get_u64()?;
            let updated_log_index = cur.get_u64()?;

            let create_bytes = cur.get_array::<{ JobCreateRequest::WIRE_LEN }>()?;
            let create_request = JobCreateRequest::decode(&create_bytes)?;

            let current_placement = if flags & 0x01 != 0 {
                let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                Some(PlacementRecord::decode(&p_bytes)?)
            } else {
                None
            };
            let open_move_intent = if flags & 0x02 != 0 {
                let m_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                Some(PlacementRecord::decode(&m_bytes)?)
            } else {
                None
            };
            let last_exit = if flags & 0x04 != 0 {
                let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                Some(ExitRecord::decode(&e_bytes)?)
            } else {
                None
            };

            match state {
                JobState::Pending => {
                    if current_placement.is_some() || last_exit.is_some() {
                        return Err(LogError::Corruption(
                            "pending sandbox in snapshot has placement or exit".into(),
                        ));
                    }
                }
                JobState::Placed | JobState::Running => {
                    if current_placement.is_none() || last_exit.is_some() {
                        return Err(LogError::Corruption(
                            "placed/running sandbox in snapshot missing placement or has exit"
                                .into(),
                        ));
                    }
                }
                JobState::Exited => {
                    if current_placement.is_some()
                        || open_move_intent.is_some()
                        || last_exit.is_none()
                    {
                        return Err(LogError::Corruption(
                            "exited sandbox in snapshot has invalid placement/exit state".into(),
                        ));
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
                },
            );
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

    fn apply_create_committed(&mut self, log_index: u64, job_id: JobId, request: JobCreateRequest) {
        self.log_index = log_index;
        self.next_sequence = self.next_sequence.max(job_id.sequence + 1);
        self.dedup.insert(
            request.request_id,
            DedupEntry {
                job_id,
                deadline_unix_ms: request.deadline_unix_ms,
            },
        );

        match request.flags.mode() {
            CreateMode::Create => {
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
                    },
                );
            }
            CreateMode::Resume => {
                self.placements.remove(&job_id.sequence);
                if let Some(existing) = self.jobs.get_mut(&job_id.sequence) {
                    existing.create_request = request;
                    existing.state = JobState::Pending;
                    existing.current_placement = None;
                    existing.open_move_intent = None;
                    existing.last_exit = None;
                    existing.exit_count = 0;
                    existing.incarnation = existing.incarnation.saturating_add(1);
                    existing.updated_log_index = log_index;
                } else {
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
                        },
                    );
                }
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
            .expect("validated sandbox exists");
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

    fn apply_exit_committed(&mut self, log_index: u64, record: ExitRecord) {
        self.log_index = log_index;
        self.placements.remove(&record.job_id.sequence);
        let entry = self
            .jobs
            .get_mut(&record.job_id.sequence)
            .expect("validated sandbox exists");
        entry.state = JobState::Exited;
        entry.current_placement = None;
        if entry.open_move_intent.take().is_some() {
            self.open_move_sequences
                .retain(|&s| s != record.job_id.sequence);
        }
        entry.last_exit = Some(record);
        entry.exit_count = 1;
        entry.total_exits = entry.total_exits.saturating_add(1);
        entry.updated_log_index = log_index;
    }

    fn apply_term_advance_committed(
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
                self.apply_create_committed(idx, assigned_job_id, request);
            }
            WalPayload::Placement(p) => {
                if p.epoch.0 == u64::MAX {
                    return Err(LogError::Corruption(format!(
                        "WAL placement epoch overflow at index {idx}"
                    )));
                }
                if !self.jobs.contains_key(&p.job_id.sequence) {
                    return Err(LogError::Corruption(format!(
                        "WAL placement for unknown sandbox {:?} at index {idx}",
                        p.job_id
                    )));
                }
                self.apply_placement_committed(idx, p);
            }
            WalPayload::Exit(e) => {
                if !self.jobs.contains_key(&e.job_id.sequence) {
                    return Err(LogError::Corruption(format!(
                        "WAL exit for unknown sandbox {:?} at index {idx}",
                        e.job_id
                    )));
                }
                self.apply_exit_committed(idx, e);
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

        let mut sandbox_entries: Vec<&JobEntry> = self.jobs.values().collect();
        sandbox_entries.sort_unstable_by_key(|e| e.job_id);

        let estimated_payload = 44 + dedup_entries.len() * 34 + sandbox_entries.len() * 320;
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

        out.extend_from_slice(&(sandbox_entries.len() as u64).to_le_bytes());
        for entry in &sandbox_entries {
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

fn validate_create_request(req: &JobCreateRequest) -> Result<(), LogError> {
    if !is_supported_version(req.record_version) {
        return Err(LogError::Wire(WireError::UnsupportedVersion(
            req.record_version,
        )));
    }
    req.flags.validate()?;
    match req.flags.mode() {
        CreateMode::Create if !req.job_id.is_zero() => {
            return Err(LogError::Wire(WireError::InvalidField(
                "job_id must be zero for CreateMode::Create",
            )));
        }
        CreateMode::Resume if req.job_id.is_zero() => {
            return Err(LogError::Wire(WireError::InvalidField(
                "job_id must be non-zero for CreateMode::Resume",
            )));
        }
        _ => {}
    }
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
