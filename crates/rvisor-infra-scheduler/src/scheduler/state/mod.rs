//! Core in-memory scheduler state, worker tracking, exclusions, and placement batch preparation.

mod dispatch;
mod types;

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::Location;
use std::sync::Arc;
#[cfg(test)]
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_protocol::{
    DrainResponse, ExitRecord, JobId, LeaderTerm, LeaseTerm, PlacementEpoch, ShardId,
    TerminateResponse, WorkerId,
};

use crate::batch::BatchBacklog;
use crate::billing::QuotaBillingEnforcer;
use crate::blackout::RegionBlackoutCoordinator;
use crate::diagnostics::Diagnostics;
use crate::reservations::ReservationTracker;
use crate::table::WorkerTable;

use super::config::RefusalKind;
use super::shared::compute_retry_backoff;
use super::{
    DEFAULT_ALL_EXCLUDED_TIMEOUT_MS, DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
    DEFAULT_EXCLUSION_MAX_BACKOFF_MS, MAX_PENDING_EXITS, MAX_REFUSED_JOBS_HISTORY,
    MAX_REMEMBERED_IDENTITIES,
};

#[cfg(test)]
pub(super) use types::PlacementEvent;
pub(super) use types::{
    ActivePlacement, DisconnectedRpcs, DispatchItem, ExclusionEntry, ExclusionKind, JobPhase,
    PendingCancel, PendingExit, ReplySlot, RpcWaiterKey, TrackedJob, WorkerEntry,
};

pub(super) struct SchedulerState {
    pub(super) diagnostics: Diagnostics,
    pub(super) leader_term: LeaderTerm,
    pub(super) shutdown: bool,
    pub(super) workers: HashMap<WorkerId, WorkerEntry>,
    /// Lease term of each worker's most recent session, kept after it ends.
    pub(super) latest_session: HashMap<WorkerId, LeaseTerm>,
    pub(super) worker_table: WorkerTable,
    pub(super) reservations: ReservationTracker,
    pub(super) placement_seed: u64,
    pub(super) identity_to_worker_id: HashMap<String, WorkerId>,
    pub(super) jobs: HashMap<JobId, TrackedJob>,
    /// Latest worker-reported authoritative dataplane `last_active_ms` per live job.
    pub(super) job_last_active_ms: HashMap<JobId, u64>,
    pub(super) refused_jobs: HashMap<JobId, (u64, RefusalKind)>,
    pub(super) refused_job_order: VecDeque<JobId>,
    pub(super) pending_queue: VecDeque<JobId>,
    #[cfg(test)]
    pub(super) pause_dispatches: Option<mpsc::Receiver<()>>,
    #[cfg(test)]
    pub(super) placement_events: Option<mpsc::Sender<PlacementEvent>>,
    /// When and where this state was last locked, for a lease renewal that had to wait for it.
    pub(super) taken: (Instant, &'static Location<'static>),
    pub(super) batch_backlog: BatchBacklog,
    pub(super) batch_room_shards: u16,
    pub(super) batch_fill_after: Option<Instant>,
    pub(super) pending_cancels: HashMap<RpcWaiterKey, PendingCancel>,
    pub(super) pending_drains: HashMap<RpcWaiterKey, Arc<ReplySlot<DrainResponse>>>,
    pub(super) pending_terminates: HashMap<RpcWaiterKey, Arc<ReplySlot<TerminateResponse>>>,
    pub(super) session_leases: HashMap<(WorkerId, LeaseTerm), Instant>,
    pub(super) exclusion_initial_backoff_ms: u64,
    pub(super) exclusion_max_backoff_ms: u64,
    pub(super) all_excluded_timeout_ms: u64,
    pub(super) exits_in_flight: HashSet<JobId>,
    pub(super) pending_exits: HashMap<(JobId, PlacementEpoch), PendingExit>,
    pub(super) pending_exit_order: VecDeque<(JobId, PlacementEpoch)>,
    pub(super) local_region: Option<String>,
    pub(super) blackout_coordinator: Option<RegionBlackoutCoordinator>,
    pub(super) billing: Option<Arc<QuotaBillingEnforcer>>,
}

impl SchedulerState {
    pub(super) fn new(
        shard_id: ShardId,
        initial_leader_term: LeaderTerm,
        diagnostics: Diagnostics,
    ) -> Self {
        Self {
            diagnostics,
            leader_term: initial_leader_term,
            shutdown: false,
            workers: HashMap::new(),
            latest_session: HashMap::new(),
            worker_table: WorkerTable::new(),
            reservations: ReservationTracker::new(shard_id),
            placement_seed: 0,
            identity_to_worker_id: HashMap::new(),
            jobs: HashMap::new(),
            job_last_active_ms: HashMap::new(),
            refused_jobs: HashMap::new(),
            refused_job_order: VecDeque::new(),
            pending_queue: VecDeque::new(),
            #[cfg(test)]
            pause_dispatches: None,
            #[cfg(test)]
            placement_events: None,
            taken: (Instant::now(), Location::caller()),
            batch_backlog: BatchBacklog::new(),
            batch_room_shards: 1,
            batch_fill_after: None,
            pending_cancels: HashMap::new(),
            pending_drains: HashMap::new(),
            pending_terminates: HashMap::new(),
            session_leases: HashMap::new(),
            exclusion_initial_backoff_ms: DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
            exclusion_max_backoff_ms: DEFAULT_EXCLUSION_MAX_BACKOFF_MS,
            all_excluded_timeout_ms: DEFAULT_ALL_EXCLUDED_TIMEOUT_MS,
            exits_in_flight: HashSet::new(),
            pending_exits: HashMap::new(),
            pending_exit_order: VecDeque::new(),
            local_region: None,
            blackout_coordinator: None,
            billing: None,
        }
    }

    /// Record a worker exclusion on `job_id` with exponential backoff for transient refusals
    /// or permanent exclusion for `InvalidSpec`.
    pub(super) fn exclude_worker_for_job(
        &mut self,
        job_id: JobId,
        worker_id: WorkerId,
        kind: ExclusionKind,
        now: Instant,
    ) {
        let initial_ms = self.exclusion_initial_backoff_ms;
        let max_ms = self.exclusion_max_backoff_ms;
        let all_live_excluded = {
            let Some(job) = self.jobs.get_mut(&job_id) else {
                return;
            };
            let prev = job.excluded_workers.get(&worker_id).copied();
            let entry = if kind == ExclusionKind::InvalidSpec
                || prev.is_some_and(|e| e.kind == ExclusionKind::InvalidSpec)
            {
                ExclusionEntry {
                    kind: ExclusionKind::InvalidSpec,
                    expires_at: None,
                    strikes: prev.map_or(1, |e| e.strikes.saturating_add(1)),
                }
            } else {
                let strikes = prev.map_or(1, |e| e.strikes.saturating_add(1));
                let shift = strikes.saturating_sub(1).min(10);
                let backoff_ms = initial_ms.saturating_mul(1u64 << shift).min(max_ms);
                ExclusionEntry {
                    kind,
                    expires_at: Some(now + Duration::from_millis(backoff_ms)),
                    strikes,
                }
            };
            job.excluded_workers.insert(worker_id, entry);
            !self.workers.is_empty()
                && self.workers.keys().all(|wid| {
                    job.excluded_workers
                        .get(wid)
                        .is_some_and(|e| e.is_active(now))
                })
        };
        if all_live_excluded && let Some(job) = self.jobs.get_mut(&job_id) {
            job.all_excluded_since.get_or_insert(now);
        }
    }

    /// Queue a scheduler-written exit for bounded retry on the log poller's cadence (`Issue #523`).
    pub(super) fn enqueue_pending_exit(
        &mut self,
        record: ExitRecord,
        ready_failure_message: Option<String>,
        ready_reported: bool,
        now: Instant,
    ) {
        let key = (record.job_id, record.epoch);
        let attempts = self
            .pending_exits
            .get(&key)
            .map_or(1, |e| e.attempts.saturating_add(1));
        let retry_after = now + compute_retry_backoff(attempts);
        let newly_inserted = self
            .pending_exits
            .insert(
                key,
                PendingExit {
                    record,
                    ready_failure_message,
                    ready_reported,
                    retry_after,
                    attempts,
                },
            )
            .is_none();
        if newly_inserted {
            self.pending_exit_order.push_back(key);
        }
        while self.pending_exits.len() > MAX_PENDING_EXITS {
            let Some(oldest) = self.pending_exit_order.pop_front() else {
                break;
            };
            self.pending_exits.remove(&oldest);
        }
    }

    pub(super) fn remove_pending_exit(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        self.pending_exits.remove(&(job_id, epoch));
        if self.pending_exit_order.len() > self.pending_exits.len().saturating_mul(2).max(64) {
            self.pending_exit_order
                .retain(|k| self.pending_exits.contains_key(k));
        }
    }

    pub(super) fn prune_superseded_pending_exits(
        &mut self,
        job_id: JobId,
        min_live_epoch: PlacementEpoch,
    ) {
        self.pending_exits
            .retain(|&(jid, ep), _| jid != job_id || ep >= min_live_epoch);
    }

    pub(super) fn earliest_pending_exit_retry(&self) -> Option<Instant> {
        self.pending_exits
            .values()
            .filter(|e| !self.exits_in_flight.contains(&e.record.job_id))
            .map(|e| e.retry_after)
            .min()
    }

    /// When the lease of session `(worker_id, lease_term)` ends; `None` once it has.
    pub(super) fn session_lease_expires_at(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Option<Instant> {
        self.session_leases.get(&(worker_id, lease_term)).copied()
    }

    pub(super) fn extend_session_lease(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        expires_at: Instant,
    ) {
        let entry = self
            .session_leases
            .entry((worker_id, lease_term))
            .or_insert(expires_at);
        *entry = (*entry).max(expires_at);
    }

    /// Record a permanently refused job in the bounded FIFO refusal history
    /// (separate from live `self.jobs`), returning `true` if this `(job_id, create_log_index)`
    /// was newly refused (and `false` if already recorded at `>= create_log_index`).
    pub(super) fn record_refused_job(
        &mut self,
        job_id: JobId,
        create_log_index: u64,
        reason: RefusalKind,
    ) -> bool {
        if let Some(&(prev_idx, _)) = self.refused_jobs.get(&job_id)
            && create_log_index <= prev_idx
        {
            return false;
        }
        self.jobs.remove(&job_id);
        let newly_inserted = self
            .refused_jobs
            .insert(job_id, (create_log_index, reason))
            .is_none();
        if newly_inserted {
            self.refused_job_order.push_back(job_id);
        }
        while self.refused_jobs.len() > MAX_REFUSED_JOBS_HISTORY {
            let Some(oldest) = self.refused_job_order.pop_front() else {
                break;
            };
            self.refused_jobs.remove(&oldest);
        }
        true
    }

    pub(super) fn worker_summary(&self, worker_id: WorkerId) -> Option<WorkerSummary> {
        self.workers
            .get(&worker_id)
            .map(|w| w.to_summary(&self.worker_table, &self.reservations))
    }

    pub(super) fn enqueue_pending_back(&mut self, job_id: JobId) {
        self.enqueue_pending(job_id, false);
    }

    pub(super) fn enqueue_pending_front(&mut self, job_id: JobId) {
        self.enqueue_pending(job_id, true);
    }

    pub(super) fn enqueue_pending(&mut self, job_id: JobId, front: bool) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        if job.phase != JobPhase::Pending || job.queued || job.exiting {
            return;
        }
        job.queued = true;
        match job.batch_promote_at {
            Some(at) => {
                self.batch_backlog.insert(at, job_id);
            }
            None if front => self.pending_queue.push_front(job_id),
            None => self.pending_queue.push_back(job_id),
        }
    }

    /// Release an unreflected shard reservation from `worker_id` regardless of whether
    /// the worker rejoined with a newer `LeaseTerm`.
    pub(super) fn release_active_reservation(
        &mut self,
        worker_id: WorkerId,
        reservation_seq: Option<u64>,
        job_id: JobId,
    ) -> Option<WorkerSummary> {
        let released = match reservation_seq {
            Some(seq) => self.reservations.release_by_seq(worker_id, seq),
            None => false,
        };
        if !released {
            let _ = self.reservations.release_by_job(worker_id, job_id);
        }
        self.worker_summary(worker_id)
    }

    pub(super) fn drain_rpcs_for_session(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> DisconnectedRpcs {
        let cancel_keys: Vec<RpcWaiterKey> = self
            .pending_cancels
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let cancels = cancel_keys
            .into_iter()
            .filter_map(|k| self.pending_cancels.remove(&k).map(|p| p.slot))
            .collect();

        let drain_keys: Vec<RpcWaiterKey> = self
            .pending_drains
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let drains = drain_keys
            .into_iter()
            .filter_map(|k| self.pending_drains.remove(&k))
            .collect();

        let term_keys: Vec<RpcWaiterKey> = self
            .pending_terminates
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let terminates = term_keys
            .into_iter()
            .filter_map(|k| self.pending_terminates.remove(&k))
            .collect();

        DisconnectedRpcs {
            cancels,
            drains,
            terminates,
        }
    }

    pub(super) fn prune_inactive_identities_if_needed(&mut self) {
        if self.identity_to_worker_id.len() <= MAX_REMEMBERED_IDENTITIES {
            return;
        }
        let active_ids: HashSet<WorkerId> = self.workers.keys().copied().collect();
        self.identity_to_worker_id
            .retain(|_, wid| active_ids.contains(wid));
    }
}
