use rvisor_protocol::{
    Attempt, BlobId, CreateMode, Digest, ExitReason, ExitRecord, JobCreateRequest, JobId,
    LeaderTerm, PlacementEpoch, PlacementKind, PlacementRecord, ProjectId, RECORD_VERSION,
    WireError, WorkerId,
};

use super::staged::{
    ValidatedCreate, ValidatedExit, apply_exit_to_entry, assign_job_id, resumed_record,
    validate_create_against, validate_exit_against, validate_placement_against,
};
use super::{
    CreateOutcome, DedupEntry, ExitOutcome, JobEntry, JobState, PlacementOutcome, ShardLog,
    validate_exit_result_for,
};
use crate::error::LogError;
use crate::wal::{WalPayload, WalRecord, WalStorage};

impl ShardLog {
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
        manifest: Digest,
    ) -> Result<Option<WalRecord>, LogError> {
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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

    #[inline]
    pub(super) fn check_leader_term(&self, leader_term: LeaderTerm) -> Result<(), LogError> {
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

    pub(super) fn apply_placement_committed(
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
            WalPayload::RegisterGroup {
                spec,
                member_job_ids,
                created_unix_ms,
            } => {
                let _ = self.apply_register_group_committed(
                    record.log_index,
                    spec.clone(),
                    member_job_ids.clone(),
                    *created_unix_ms,
                );
            }
            WalPayload::RemoveGroup { group_id } => {
                self.apply_remove_group_committed(record.log_index, *group_id);
            }
            WalPayload::RecordSnapshotVividView {
                manifest,
                cpu_tag,
                machine_view_digest,
            } => {
                self.apply_record_snapshot_vivid_view_committed(
                    record.log_index,
                    *manifest,
                    super::VividSnapshotView {
                        cpu_tag: cpu_tag.clone(),
                        machine_view_digest: *machine_view_digest,
                    },
                );
            }
        }
    }

    pub(super) fn replay_wal_record(&mut self, record: WalRecord) -> Result<(), LogError> {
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
                        "invalid assigned job_id {assigned_job_id} in WAL at index {idx}"
                    )));
                }
                match request.flags.mode() {
                    CreateMode::Create => {
                        if assigned_job_id.sequence < self.next_sequence
                            || self.jobs.contains_key(&assigned_job_id.sequence)
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL create has non-monotonic or duplicate job {assigned_job_id} at index {idx}"
                            )));
                        }
                    }
                    CreateMode::Resume => {
                        if assigned_job_id != request.job_id
                            || assigned_job_id.sequence >= self.next_sequence
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL resume job_id {assigned_job_id} invalid at index {idx}"
                            )));
                        }
                        let Some(existing) = self.jobs.get(&assigned_job_id.sequence) else {
                            return Err(LogError::Corruption(format!(
                                "WAL resume targets unknown job {assigned_job_id} at index {idx}"
                            )));
                        };
                        if existing.state.is_live() {
                            return Err(LogError::Corruption(format!(
                                "WAL resume targets already-live job {assigned_job_id} at index {idx}"
                            )));
                        }
                        if existing.create_request.kind != request.kind
                            || existing.create_request.runtime != request.runtime
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL resume kind or runtime mismatch for job {assigned_job_id} at index {idx}"
                            )));
                        }
                    }
                }
                self.apply_create_committed(idx, assigned_job_id, request);
            }
            WalPayload::Placement(p) => {
                if p.job_id.shard != self.shard_id {
                    return Err(LogError::Corruption(format!(
                        "WAL placement for wrong shard {} (expected {}) at index {idx}",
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
                        "WAL placement for unknown job {} at index {idx}",
                        p.job_id
                    )));
                };
                if !entry.state.is_live() {
                    return Err(LogError::Corruption(format!(
                        "WAL placement for exited job {} at index {idx}",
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
                                "WAL MoveIntent invalid state for job {} at index {idx}",
                                p.job_id
                            )));
                        }
                    }
                    PlacementKind::MoveAborted => {
                        let Some(intent) = entry.open_move_intent else {
                            return Err(LogError::Corruption(format!(
                                "WAL MoveAborted without open intent for job {} at index {idx}",
                                p.job_id
                            )));
                        };
                        if p.worker_id != intent.worker_id
                            || p.attempt != intent.attempt
                            || p.epoch != intent.epoch
                        {
                            return Err(LogError::Corruption(format!(
                                "WAL MoveAborted mismatches open intent for job {} at index {idx}",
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
                                    "WAL Assigned mismatches open intent for job {} at index {idx}",
                                    p.job_id
                                )));
                            }
                        } else if p.epoch < entry.next_epoch {
                            return Err(LogError::Corruption(format!(
                                "WAL Assigned has stale epoch for job {} at index {idx}",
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
                        "WAL exit for wrong shard {} (expected {}) at index {idx}",
                        e.job_id, self.shard_id
                    )));
                }
                let Some(entry) = self.jobs.get(&e.job_id.sequence) else {
                    return Err(LogError::Corruption(format!(
                        "WAL exit for unknown job {} at index {idx}",
                        e.job_id
                    )));
                };
                if let Err(err) =
                    validate_exit_result_for(entry.create_request.kind, e.reason, result)
                {
                    return Err(LogError::Corruption(format!(
                        "WAL exit has invalid result for job {} at index {idx}: {err}",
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
                            "WAL exit for already-exited job {} at index {idx}",
                            e.job_id
                        )));
                    }
                    self.apply_exit_committed(idx, e, result);
                    return Ok(());
                }
                if e.reason == ExitReason::Moved && entry.open_move_intent.is_some() {
                    return Err(LogError::Corruption(format!(
                        "WAL contains non-terminal ExitReason::Moved for job {} at index {idx}",
                        e.job_id
                    )));
                }
                let Some(cur) = entry.current_placement else {
                    return Err(LogError::Corruption(format!(
                        "WAL exit for unplaced job {} at index {idx}",
                        e.job_id
                    )));
                };
                if (e.worker_id, e.attempt, e.epoch) != (cur.worker_id, cur.attempt, cur.epoch) {
                    return Err(LogError::Corruption(format!(
                        "WAL exit mismatches current placement for job {} at index {idx}",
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
                        "WAL manifest owner for wrong shard {job_id} (expected {}) at index {idx}",
                        self.shard_id
                    )));
                }
                if !self.jobs.contains_key(&job_id.sequence) {
                    return Err(LogError::Corruption(format!(
                        "WAL manifest owner for unknown job {job_id} at index {idx}"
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
            WalPayload::RegisterGroup {
                spec,
                member_job_ids,
                created_unix_ms,
            } => {
                for &job_id in &member_job_ids {
                    if job_id.shard != self.shard_id {
                        return Err(LogError::Corruption(format!(
                            "WAL register group member for wrong shard {:?} (expected {}) at index {idx}",
                            job_id, self.shard_id
                        )));
                    }
                    if !self.jobs.contains_key(&job_id.sequence) {
                        return Err(LogError::Corruption(format!(
                            "WAL register group member for unknown job {job_id:?} at index {idx}"
                        )));
                    }
                }
                self.apply_register_group_committed(idx, spec, member_job_ids, created_unix_ms)
                    .map_err(|err| {
                        LogError::Corruption(format!(
                            "WAL register group failed at index {idx}: {err}"
                        ))
                    })?;
            }
            WalPayload::RemoveGroup { group_id } => {
                self.apply_remove_group_committed(idx, group_id);
            }
            WalPayload::RecordSnapshotVividView {
                manifest,
                cpu_tag,
                machine_view_digest,
            } => {
                if manifest == [0u8; 32] {
                    return Err(LogError::Corruption(format!(
                        "WAL record snapshot vivid view has zero manifest digest at index {idx}"
                    )));
                }
                if let Some(ref tag) = cpu_tag {
                    rvisor_protocol::validate_vivid_cpu_tag(tag)?;
                }
                self.apply_record_snapshot_vivid_view_committed(
                    idx,
                    manifest,
                    super::VividSnapshotView {
                        cpu_tag,
                        machine_view_digest,
                    },
                );
            }
        }
        Ok(())
    }

    /// Return the durably recorded Vivid snapshot compatibility view for `manifest`, if any.
    pub fn snapshot_vivid_view(&self, manifest: &Digest) -> Option<&super::VividSnapshotView> {
        self.snapshot_vivid_views.get(manifest)
    }

    /// Durably record the Vivid snapshot compatibility view for `manifest` (`#2156`).
    pub fn record_snapshot_vivid_view(
        &mut self,
        manifest: Digest,
        view: super::VividSnapshotView,
    ) -> Result<(), LogError> {
        let wal_record = self.prepare_record_snapshot_vivid_view(manifest, view)?;
        if let Some(wal) = self.wal.as_mut() {
            wal.append(&wal_record)?;
        }
        let WalPayload::RecordSnapshotVividView {
            manifest,
            cpu_tag,
            machine_view_digest,
        } = wal_record.payload
        else {
            unreachable!()
        };
        self.apply_record_snapshot_vivid_view_committed(
            wal_record.log_index,
            manifest,
            super::VividSnapshotView {
                cpu_tag,
                machine_view_digest,
            },
        );
        Ok(())
    }

    pub(crate) fn prepare_record_snapshot_vivid_view(
        &self,
        manifest: Digest,
        view: super::VividSnapshotView,
    ) -> Result<WalRecord, LogError> {
        if manifest == [0u8; 32] {
            return Err(LogError::Wire(rvisor_protocol::WireError::InvalidField(
                "record_snapshot_vivid_view.manifest",
            )));
        }
        if let Some(ref tag) = view.cpu_tag {
            rvisor_protocol::validate_vivid_cpu_tag(tag)?;
        }
        let next_index = self.log_index.checked_add(1).ok_or_else(|| {
            LogError::Corruption("log_index overflow recording snapshot vivid view".into())
        })?;
        Ok(WalRecord {
            log_index: next_index,
            payload: WalPayload::RecordSnapshotVividView {
                manifest,
                cpu_tag: view.cpu_tag,
                machine_view_digest: view.machine_view_digest,
            },
        })
    }

    pub(crate) fn apply_record_snapshot_vivid_view_committed(
        &mut self,
        log_index: u64,
        manifest: Digest,
        view: super::VividSnapshotView,
    ) {
        self.log_index = log_index;
        self.snapshot_vivid_views.insert(manifest, view);
    }
}
