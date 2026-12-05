//! Atomic gang placement and `JobGroup` membership / fate-sharing tracking (`#2901`).

use std::collections::{HashMap, HashSet};

use rvisor_protocol::{
    ExitReason, GroupFateSharing, JobGroupSpec, JobId, LeaderTerm, PlacementKind, PlacementRecord,
    ProjectId,
};

use crate::error::LogError;
use crate::util::FastBuildHasher;
use crate::wal::{WalPayload, WalRecord};

use super::staged::validate_placement_against;
use super::{JobState, PlacementOutcome, ShardLog};

/// Per-member status snapshot inside a [`JobGroupState`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct JobGroupMemberStatus {
    pub job_id: JobId,
    pub rank: u16,
    pub state: JobState,
}

/// Snapshot of a registered `JobGroup` and the live/pending/exited status of its members.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobGroupState {
    pub spec: JobGroupSpec,
    pub member_job_ids: Vec<JobId>,
    pub members: Vec<JobGroupMemberStatus>,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct RegisteredGroup {
    pub(crate) spec: JobGroupSpec,
    pub(crate) member_job_ids: Vec<JobId>,
    pub(crate) created_unix_ms: u64,
    pub(crate) updated_unix_ms: u64,
}

/// In-memory `JobGroup` registry mapping `group_id -> (spec, member_job_ids)` and
/// `JobId -> (group_id, rank)` in O(1).
#[derive(Clone, Debug, Default)]
pub struct JobGroupRegistry {
    groups: HashMap<u64, RegisteredGroup, FastBuildHasher>,
    job_to_group: HashMap<JobId, (u64, u16), FastBuildHasher>,
}

impl JobGroupRegistry {
    /// Create an empty [`JobGroupRegistry`].
    pub fn new() -> Self {
        Self {
            groups: HashMap::with_hasher(FastBuildHasher::new()),
            job_to_group: HashMap::with_hasher(FastBuildHasher::new()),
        }
    }

    /// Register a validated `JobGroupSpec` and its ordered `world_size` member `JobId`s.
    pub fn register_group(
        &mut self,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
    ) -> Result<(), LogError> {
        self.register_group_at(spec, member_job_ids, 0, 0)
    }

    /// Register a validated `JobGroupSpec` with explicit creation/update timestamps.
    pub fn register_group_at(
        &mut self,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
        updated_unix_ms: u64,
    ) -> Result<(), LogError> {
        self.validate_register(&spec, &member_job_ids)?;
        let group_id = spec.group_id;
        for (rank, &job_id) in member_job_ids.iter().enumerate() {
            self.job_to_group.insert(job_id, (group_id, rank as u16));
        }
        self.groups.insert(
            group_id,
            RegisteredGroup {
                spec,
                member_job_ids,
                created_unix_ms,
                updated_unix_ms,
            },
        );
        Ok(())
    }

    /// Pre-validate group registration without mutating the registry.
    pub(crate) fn validate_register(
        &self,
        spec: &JobGroupSpec,
        member_job_ids: &[JobId],
    ) -> Result<(), LogError> {
        spec.validate()?;
        let group_id = spec.group_id;
        if member_job_ids.len() != usize::from(spec.world_size) {
            return Err(LogError::GroupConflict {
                group_id,
                reason: format!(
                    "member count {} does not match world_size {}",
                    member_job_ids.len(),
                    spec.world_size
                ),
            });
        }
        if self.groups.contains_key(&group_id) {
            return Err(LogError::GroupConflict {
                group_id,
                reason: "group already registered".into(),
            });
        }

        let mut seen: HashSet<JobId, FastBuildHasher> =
            HashSet::with_capacity_and_hasher(member_job_ids.len(), FastBuildHasher::new());
        for &job_id in member_job_ids {
            if !seen.insert(job_id) {
                return Err(LogError::GroupConflict {
                    group_id,
                    reason: format!("duplicate member job_id {job_id}"),
                });
            }
            if let Some(&(other_group, _)) = self.job_to_group.get(&job_id) {
                return Err(LogError::GroupConflict {
                    group_id,
                    reason: format!("member {job_id} already belongs to group {other_group}"),
                });
            }
        }
        Ok(())
    }

    /// Remove a registered group by `group_id`. Returns `true` if the group existed.
    pub fn remove_group(&mut self, group_id: u64) -> bool {
        let Some(removed) = self.groups.remove(&group_id) else {
            return false;
        };
        for job_id in removed.member_job_ids {
            self.job_to_group.remove(&job_id);
        }
        true
    }

    /// Returns `true` when no groups are registered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Returns `true` if `group_id` is currently registered.
    #[inline]
    pub fn contains(&self, group_id: u64) -> bool {
        self.groups.contains_key(&group_id)
    }

    /// Iterate all registered groups in deterministic ascending `group_id` order.
    pub(crate) fn sorted_groups(&self) -> Vec<&RegisteredGroup> {
        let mut out: Vec<&RegisteredGroup> = self.groups.values().collect();
        out.sort_unstable_by_key(|g| g.spec.group_id);
        out
    }

    /// Look up `(group_id, rank)` for a member job in O(1).
    #[inline]
    pub fn group_of_job(&self, job_id: JobId) -> Option<(u64, u16)> {
        self.job_to_group.get(&job_id).copied()
    }

    /// Return the registered [`JobGroupSpec`] for `group_id`, if present.
    #[inline]
    pub fn spec(&self, group_id: u64) -> Option<&JobGroupSpec> {
        self.groups.get(&group_id).map(|g| &g.spec)
    }

    /// Return the ordered member `JobId` slice for `group_id`, if present.
    #[inline]
    pub fn member_job_ids(&self, group_id: u64) -> Option<&[JobId]> {
        self.groups
            .get(&group_id)
            .map(|g| g.member_job_ids.as_slice())
    }
}

impl ShardLog {
    /// Validate an atomic gang placement batch against current committed state without
    /// mutating any job or writing to WAL.
    pub(crate) fn prepare_gang_placement(
        &self,
        leader_term: LeaderTerm,
        group_id: u64,
        placements: &[PlacementRecord],
    ) -> Result<Vec<WalRecord>, LogError> {
        self.check_leader_term(leader_term)?;
        if placements.is_empty() {
            return Err(LogError::GangPlacementRejected {
                group_id,
                reason: "empty gang placement batch".into(),
            });
        }

        let mut seen_jobs: HashSet<JobId, FastBuildHasher> =
            HashSet::with_capacity_and_hasher(placements.len(), FastBuildHasher::new());
        let mut records = Vec::with_capacity(placements.len());
        let mut next_log_index = self.log_index;

        for &record in placements {
            if record.kind != PlacementKind::Assigned {
                return Err(LogError::GangPlacementRejected {
                    group_id,
                    reason: format!(
                        "member {} placement must be Assigned, got {:?}",
                        record.job_id, record.kind
                    ),
                });
            }
            if record.worker_id == 0 {
                return Err(LogError::GangPlacementRejected {
                    group_id,
                    reason: format!("member {} has invalid worker_id 0", record.job_id),
                });
            }
            if record.epoch.0 == 0 {
                return Err(LogError::GangPlacementRejected {
                    group_id,
                    reason: format!("member {} has invalid epoch 0", record.job_id),
                });
            }
            if !seen_jobs.insert(record.job_id) {
                return Err(LogError::GangPlacementRejected {
                    group_id,
                    reason: format!("duplicate job_id {} in gang batch", record.job_id),
                });
            }

            // Standard per-record validation (version, shard, job exists, live, epoch).
            let _ = validate_placement_against(
                self.shard_id,
                self.leader_term,
                next_log_index,
                |seq| self.jobs.get(&seq),
                leader_term,
                record,
            )?;

            // Gang placement requires every member to be strictly Pending (not already placed).
            let entry = self
                .jobs
                .get(&record.job_id.sequence)
                .ok_or(LogError::JobNotFound(record.job_id))?;
            if entry.state != JobState::Pending || entry.current_placement.is_some() {
                return Err(LogError::GangPlacementRejected {
                    group_id,
                    reason: format!(
                        "member {} is not pending (state={:?})",
                        record.job_id, entry.state
                    ),
                });
            }

            next_log_index = next_log_index
                .checked_add(1)
                .ok_or(LogError::CounterOverflow("log_index"))?;
            records.push(WalRecord {
                log_index: next_log_index,
                payload: WalPayload::Placement(record),
            });
        }

        Ok(records)
    }

    /// Apply a pre-validated gang placement WAL batch to in-memory committed state.
    pub(crate) fn apply_gang_placement_committed(
        &mut self,
        wal_records: &[WalRecord],
    ) -> Vec<PlacementOutcome> {
        let mut outcomes = Vec::with_capacity(wal_records.len());
        for wal_rec in wal_records {
            if let WalPayload::Placement(record) = wal_rec.payload {
                let next_epoch = self.apply_placement_committed(wal_rec.log_index, record);
                outcomes.push(PlacementOutcome {
                    record,
                    next_epoch,
                    log_index: wal_rec.log_index,
                });
            }
        }
        outcomes
    }

    /// Atomically commit all `N` placements for a `JobGroup` gang (`#2901`).
    ///
    /// Pre-validates leader term and every member `PlacementRecord` (job exists, is `Pending`,
    /// no duplicate `job_id`, valid `worker_id` and `epoch`) BEFORE mutating any job or writing
    /// to WAL. If any member fails validation or WAL append fails, zero jobs are placed.
    pub fn append_gang_placement(
        &mut self,
        leader_term: LeaderTerm,
        group_id: u64,
        placements: &[PlacementRecord],
    ) -> Result<Vec<PlacementOutcome>, LogError> {
        let wal_records = self.prepare_gang_placement(leader_term, group_id, placements)?;
        if let Some(wal) = &mut self.wal {
            wal.append_batch(&wal_records)?;
        }
        Ok(self.apply_gang_placement_committed(&wal_records))
    }

    /// Pre-validate durable `JobGroup` registration without mutating state or writing WAL.
    pub(crate) fn prepare_register_group(
        &self,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    ) -> Result<WalRecord, LogError> {
        for &job_id in &member_job_ids {
            if job_id.shard != self.shard_id {
                return Err(LogError::WrongShard {
                    expected: self.shard_id,
                    got: job_id.shard,
                });
            }
            if !self.jobs.contains_key(&job_id.sequence) {
                return Err(LogError::JobNotFound(job_id));
            }
        }
        self.groups.validate_register(&spec, &member_job_ids)?;
        let next_log_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;
        Ok(WalRecord {
            log_index: next_log_index,
            payload: WalPayload::RegisterGroup {
                spec,
                member_job_ids,
                created_unix_ms,
            },
        })
    }

    /// Apply a pre-validated `RegisterGroup` WAL record to committed in-memory state.
    pub(crate) fn apply_register_group_committed(
        &mut self,
        log_index: u64,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    ) -> Result<(), LogError> {
        self.groups
            .register_group_at(spec, member_job_ids, created_unix_ms, created_unix_ms)?;
        self.log_index = log_index;
        Ok(())
    }

    /// Durably register a `JobGroup` and its ordered member `JobId`s (all must exist on this shard).
    pub fn register_group(
        &mut self,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
    ) -> Result<(), LogError> {
        self.register_group_at(spec, member_job_ids, 0)
    }

    /// Durably register a `JobGroup` with an explicit `created_unix_ms` timestamp.
    pub fn register_group_at(
        &mut self,
        spec: JobGroupSpec,
        member_job_ids: Vec<JobId>,
        created_unix_ms: u64,
    ) -> Result<(), LogError> {
        let wal_record = self.prepare_register_group(spec, member_job_ids, created_unix_ms)?;
        if let Some(wal) = &mut self.wal {
            wal.append(&wal_record)?;
        }
        let WalPayload::RegisterGroup {
            spec,
            member_job_ids,
            created_unix_ms,
        } = wal_record.payload
        else {
            unreachable!()
        };
        self.apply_register_group_committed(
            wal_record.log_index,
            spec,
            member_job_ids,
            created_unix_ms,
        )
    }

    /// Pre-validate durable `JobGroup` removal without mutating state or writing WAL.
    pub(crate) fn prepare_remove_group(
        &self,
        group_id: u64,
    ) -> Result<Option<WalRecord>, LogError> {
        if !self.groups.contains(group_id) {
            return Ok(None);
        }
        let next_log_index = self
            .log_index
            .checked_add(1)
            .ok_or(LogError::CounterOverflow("log_index"))?;
        Ok(Some(WalRecord {
            log_index: next_log_index,
            payload: WalPayload::RemoveGroup { group_id },
        }))
    }

    /// Apply a pre-validated `RemoveGroup` WAL record to committed in-memory state.
    pub(crate) fn apply_remove_group_committed(&mut self, log_index: u64, group_id: u64) -> bool {
        let removed = self.groups.remove_group(group_id);
        self.log_index = log_index;
        removed
    }

    /// Durably remove a registered `JobGroup`. Returns `true` if the group existed.
    pub fn remove_group(&mut self, group_id: u64) -> Result<bool, LogError> {
        let Some(wal_record) = self.prepare_remove_group(group_id)? else {
            return Ok(false);
        };
        if let Some(wal) = &mut self.wal {
            wal.append(&wal_record)?;
        }
        Ok(self.apply_remove_group_committed(wal_record.log_index, group_id))
    }

    /// List all registered `JobGroup`s in ascending `group_id` order, optionally filtered by tenant.
    pub fn list_groups(&self, tenant_id: Option<ProjectId>) -> Vec<JobGroupState> {
        self.groups
            .sorted_groups()
            .into_iter()
            .filter(|reg| tenant_id.is_none_or(|tid| reg.spec.tenant_id == tid))
            .filter_map(|reg| self.group_members(reg.spec.group_id))
            .collect()
    }

    /// Return `(group_id, rank)` if `job_id` is a registered member of a `JobGroup`.
    #[inline]
    pub fn group_of_job(&self, job_id: JobId) -> Option<(u64, u16)> {
        self.groups.group_of_job(job_id)
    }

    /// Return the current materialized state of `group_id` and all its members.
    pub fn group_members(&self, group_id: u64) -> Option<JobGroupState> {
        let reg = self.groups.groups.get(&group_id)?;
        let members = reg
            .member_job_ids
            .iter()
            .enumerate()
            .map(|(rank, &job_id)| {
                let state = self
                    .job(job_id)
                    .map_or(JobState::Exited, |entry| entry.state);
                JobGroupMemberStatus {
                    job_id,
                    rank: rank as u16,
                    state,
                }
            })
            .collect();
        Some(JobGroupState {
            spec: reg.spec.clone(),
            member_job_ids: reg.member_job_ids.clone(),
            members,
            created_unix_ms: reg.created_unix_ms,
            updated_unix_ms: reg.updated_unix_ms,
        })
    }

    /// Determine whether `job_id` exiting with `reason` triggers group fate-sharing, and
    /// return `(policy, surviving_live_peers)` when peers must be terminated or
    /// checkpoint-restarted together.
    pub fn peers_to_act_on_exit(
        &self,
        job_id: JobId,
        reason: ExitReason,
    ) -> Option<(GroupFateSharing, Vec<JobId>)> {
        let (group_id, _rank) = self.groups.group_of_job(job_id)?;
        let reg = self.groups.groups.get(&group_id)?;
        let policy = reg.spec.fate_sharing;
        if policy == GroupFateSharing::Independent {
            return None;
        }

        let triggers = match reason {
            ExitReason::Failed | ExitReason::Killed | ExitReason::Signaled => true,
            ExitReason::Moved => policy == GroupFateSharing::CheckpointRestart,
            ExitReason::Exited => self
                .job(job_id)
                .and_then(|entry| entry.last_exit)
                .is_some_and(|exit| exit.reason == ExitReason::Exited && exit.exit_code != 0),
        };
        if !triggers {
            return None;
        }

        let peers: Vec<JobId> = reg
            .member_job_ids
            .iter()
            .copied()
            .filter(|&peer| peer != job_id && self.job(peer).is_some_and(|e| e.state.is_live()))
            .collect();
        if peers.is_empty() {
            return None;
        }
        Some((policy, peers))
    }
}

#[cfg(test)]
#[path = "gang_test.rs"]
mod tests;
