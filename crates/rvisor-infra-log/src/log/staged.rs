use std::collections::HashMap;

use rvisor_protocol::{
    BlobId, CreateMode, Digest, ExitReason, ExitRecord, JobCreateRequest, JobId, JobKind,
    LeaderTerm, PlacementEpoch, PlacementKind, PlacementRecord, ProjectId, RequestId, ShardId,
    WireError, is_supported_record_version,
};

use super::{
    CreateOutcome, DedupEntry, ExitOutcome, JobEntry, JobState, PlacementOutcome, ShardLog,
    validate_exit_result_for,
};
use crate::error::LogError;
use crate::util::FastBuildHasher;
use crate::wal::{WalPayload, WalRecord};

/// The record a job holds once `resume` is applied. A job's record is replaced by each resume,
/// so what its create settled is carried over from `prev`, whatever the request said of it:
/// whether the create claimed its manifest, and the create's request id. A resume claims
/// nothing itself.
#[inline]
pub(super) fn resumed_record(
    prev: &JobCreateRequest,
    mut resume: JobCreateRequest,
) -> JobCreateRequest {
    resume.flags = resume
        .flags
        .with_claims_manifest(prev.flags.claims_manifest());
    resume.origin_request_id = prev.creating_request_id();
    resume
}

pub(super) fn validate_create_request(req: &JobCreateRequest) -> Result<(), LogError> {
    req.encode()?;
    Ok(())
}

pub(super) enum ValidatedCreate {
    Deduplicated(CreateOutcome),
    Commit {
        assigned_job_id: JobId,
        next_index: u64,
    },
}

pub(super) enum ValidatedExit {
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

pub(super) fn assign_job_id(shard_id: ShardId, sequence: u64) -> Result<JobId, LogError> {
    if sequence >= 1 << JobId::PRIVATE_NETWORK_SEQUENCE_BITS {
        return Err(LogError::CounterOverflow("job_sequence"));
    }
    Ok(JobId::new(shard_id, sequence))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_create_against<'a, D, J>(
    shard_id: ShardId,
    current_term: LeaderTerm,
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
        CreateMode::Create => assign_job_id(shard_id, next_sequence)?,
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

pub(super) fn validate_placement_against<'a, J>(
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

pub(super) fn apply_exit_to_entry(
    entry: &mut JobEntry,
    log_index: u64,
    record: ExitRecord,
    result: Option<BlobId>,
) -> Option<(ProjectId, Digest)> {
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
pub(super) fn validate_exit_against<'a, J>(
    shard_id: ShardId,
    current_term: LeaderTerm,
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
    // placement follows. Without one it is a stop: the job is left stopped, resumable.
    if record.reason == ExitReason::Moved && entry.open_move_intent.is_some() {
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
