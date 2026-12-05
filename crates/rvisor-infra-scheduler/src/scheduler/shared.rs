//! Shared scheduler runtime handles, dispatch execution, rollback, and shutdown coordination.

use std::collections::{HashMap, HashSet};
use std::net::{Shutdown, TcpStream};
use std::panic::Location;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::stage_trace;
use rvisor_protocol::{
    Attempt, CancelStatus, DrainResponse, JobId, LeaderTerm, LeaseTerm, PlacementEpoch,
    PlacementRecord, SpawnBatch, SpawnItem, TerminateResponse, WorkerId, WorkerMessage,
};

use crate::admission_policy::{WorkerCatalogSnapshot, WorkerJoinAdmissionPolicy};
use crate::billing::{ActiveBilledJob, PreemptionAction, QuotaBillingEnforcer};
use crate::diagnostics::Diagnostics;
use crate::hook_chain::{BurstPlacementContext, HookChainHandle};
use crate::log_handle::{LogHandle, PlacementAppendResult};
use crate::plugin::PluginHost;
use crate::wire::WorkerOutbound;

#[cfg(test)]
use super::exit_pipeline::PipelineEvent;
use super::state::{
    DisconnectedRpcs, DispatchItem, JobPhase, ReplySlot, SchedulerState, TrackedJob,
};
use super::{INITIAL_RETRY_BACKOFF_MS, MAX_RETRY_BACKOFF_MS, MAX_SPAWN_BATCH_ITEMS};

/// Callback notified whenever accepted worker telemetry reports dataplane job activity.
pub type JobActivitySink = Arc<dyn Fn(&[rvisor_protocol::JobActivitySample]) + Send + Sync>;

pub(super) struct SchedulerShared {
    pub(super) diagnostics: Diagnostics,
    #[cfg(test)]
    pub(super) stall_started: Option<mpsc::Sender<Instant>>,
    #[cfg(test)]
    pub(super) before_session_decode: Option<Box<dyn Fn(u64) + Send + Sync>>,
    #[cfg(test)]
    pub(super) cancel_wait_deadline: Option<Box<dyn Fn(Instant) -> Instant + Send + Sync>>,
    #[cfg(test)]
    pub(super) pipeline_event: Option<Box<dyn Fn(PipelineEvent) + Send + Sync>>,
    #[cfg(test)]
    pub(super) fail_finisher_start: bool,
    pub(super) serial_exits: AtomicBool,
    pub(super) lease_duration_ms: u64,
    pub(super) fence_margin_ms: u64,
    pub(super) telemetry_interval_ms: u32,
    pub(super) max_connections: usize,
    pub(super) session_backlog_bytes: usize,
    pub(super) tunnel_key: [u8; 32],
    pub(super) log: LogHandle,
    pub(super) plugin_host: PluginHost,
    pub(super) placement_hook_chain:
        Option<HookChainHandle<BurstPlacementContext, Option<WorkerId>>>,
    pub(super) hook_chain_evals: AtomicU64,
    pub(super) admission_policy: Option<Arc<WorkerJoinAdmissionPolicy>>,
    pub(super) worker_catalog: Option<Arc<WorkerCatalogSnapshot>>,
    pub(super) billing: Option<Arc<QuotaBillingEnforcer>>,
    pub(super) job_activity_sink: Mutex<Option<JobActivitySink>>,
    pub(super) state: Mutex<SchedulerState>,
    pub(super) placement_cv: Condvar,
    pub(super) commit_cv: Condvar,
    pub(super) lease_cv: Condvar,
    pub(super) stop: AtomicBool,
    pub(super) next_worker_id: AtomicU64,
    pub(super) next_lease_term: AtomicU64,
    pub(super) next_corr_id: AtomicU64,
    pub(super) next_sock_id: AtomicU64,
    pub(super) unsupported_kind_refusals: AtomicU64,
    pub(super) membership_shard_count: AtomicU16,
    pub(super) open_sockets: Mutex<HashMap<u64, TcpStream>>,
    pub(super) active_connections: Arc<(Mutex<usize>, Condvar)>,
}

impl SchedulerShared {
    #[track_caller]
    pub(super) fn lock_state(&self) -> MutexGuard<'_, SchedulerState> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.taken = (Instant::now(), Location::caller());
        state
    }

    #[track_caller]
    pub(super) fn after_exits<'a>(
        &self,
        mut state: MutexGuard<'a, SchedulerState>,
        blocked: impl Fn(&SchedulerState) -> Option<JobId>,
    ) -> MutexGuard<'a, SchedulerState> {
        while !state.shutdown
            && !state.exits_in_flight.is_empty()
            && let Some(_id) = blocked(&state)
        {
            #[cfg(test)]
            self.pipeline_event(PipelineEvent::Fenced(_id));
            state = self
                .commit_cv
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
            state.taken = (Instant::now(), Location::caller());
        }
        state
    }

    pub(super) fn after_exit<'a>(
        &self,
        state: MutexGuard<'a, SchedulerState>,
        job: JobId,
    ) -> MutexGuard<'a, SchedulerState> {
        self.after_exits(state, |s| s.exits_in_flight.contains(&job).then_some(job))
    }

    pub(super) fn after_worker_exits(
        &self,
        worker: WorkerId,
        lease_matches: impl Fn(LeaseTerm) -> bool,
    ) -> MutexGuard<'_, SchedulerState> {
        self.after_exits(self.lock_state(), |s| {
            s.exits_in_flight.iter().copied().find(|id| {
                s.jobs
                    .get(id)
                    .and_then(|j| j.active_placement.as_ref())
                    .is_some_and(|a| a.worker_id == worker && lease_matches(a.lease_term))
            })
        })
    }

    pub(super) fn report_slow_placement(
        &self,
        (held, dispatches, pending): (Duration, usize, usize),
    ) {
        self.diagnostics.send(format!(
            "rvisor-infra-scheduler: a placement pass held the scheduler's state for {held:?} ({dispatches} dispatches, {pending} jobs pending)"
        ));
    }

    pub(super) fn next_correlation_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn is_shutdown(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Dispatch billing preemption actions (`NotifyMaintenance` / `Terminate`) onto target
    /// workers' outbound queues, populating live `(leader_term, lease_term)` for terminates.
    pub(super) fn dispatch_preemption_actions(&self, actions: Vec<PreemptionAction>) {
        if actions.is_empty() || self.is_shutdown() {
            return;
        }
        let frames: Vec<(Arc<WorkerOutbound>, WorkerMessage)> = {
            let state = self.lock_state();
            if state.shutdown {
                return;
            }
            let leader_term = state.leader_term;
            actions
                .into_iter()
                .filter_map(|action| match action {
                    PreemptionAction::NotifyMaintenance { worker_id, request } => {
                        state.workers.get(&worker_id).map(|w| {
                            (
                                Arc::clone(&w.outbound),
                                WorkerMessage::MaintenanceNoticeRequest(request),
                            )
                        })
                    }
                    PreemptionAction::Terminate {
                        worker_id,
                        mut request,
                    } => state.workers.get(&worker_id).map(|w| {
                        request.leader_term = leader_term;
                        request.lease_term = w.lease_term;
                        (
                            Arc::clone(&w.outbound),
                            WorkerMessage::TerminateRequest(request),
                        )
                    }),
                })
                .collect()
        };
        for (outbound, msg) in frames {
            let corr = self.next_correlation_id();
            let _ = outbound.enqueue(&msg, corr);
        }
    }

    pub(super) fn execute_dispatches(&self, dispatches: Vec<DispatchItem>) {
        // Group committed SpawnItems by (worker_id, lease_term, leader_term) so
        // multiple placements onto the same worker ship in bounded SpawnBatch chunks.
        struct WorkerBatch {
            worker_id: WorkerId,
            lease_term: LeaseTerm,
            leader_term: LeaderTerm,
            outbound: Arc<WorkerOutbound>,
            items: Vec<SpawnItem>,
        }

        let mut batches: Vec<WorkerBatch> = Vec::new();
        let mut updated_workers: HashSet<WorkerId> = HashSet::new();

        // Pre-commit re-validation: verify under one state lock pass that each dispatch is
        // still the active committing placement and the target worker's lease is live.
        let mut valid_dispatches: Vec<DispatchItem> = Vec::with_capacity(dispatches.len());
        let mut rollback_summaries: Vec<WorkerSummary> = Vec::new();
        {
            let mut state = self.lock_state();
            if state.shutdown {
                return;
            }
            let now = Instant::now();
            let mut any_rolled_back = false;
            for dispatch in dispatches {
                let attempt = dispatch.placement_record.attempt;
                let epoch = dispatch.placement_record.epoch;
                let ok = !state.shutdown
                    && state.jobs.get(&dispatch.job_id).is_some_and(|j| {
                        j.active_placement.as_ref().is_some_and(|a| {
                            a.committing
                                && a.worker_id == dispatch.worker_id
                                && a.lease_term == dispatch.lease_term
                                && a.attempt == attempt
                                && a.epoch == epoch
                        })
                    })
                    && state.workers.get(&dispatch.worker_id).is_some_and(|w| {
                        w.lease_term == dispatch.lease_term
                            && !w.draining
                            && now < w.lease_expires_at
                    });
                if ok {
                    valid_dispatches.push(dispatch);
                } else {
                    if let Some(s) = rollback_failed_commit_locked(
                        &mut state,
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::RestoreWithoutBackoff,
                    ) {
                        rollback_summaries.push(s);
                    }
                    any_rolled_back = true;
                }
            }
            if any_rolled_back {
                self.commit_cv.notify_all();
                if !state.shutdown {
                    self.placement_cv.notify_all();
                }
            }
        }
        for s in rollback_summaries {
            let _ = self.log.register_worker(s);
        }
        if valid_dispatches.is_empty() {
            return;
        }

        let placement_inputs: Vec<(LeaderTerm, PlacementRecord)> = valid_dispatches
            .iter()
            .map(|d| (d.leader_term, d.placement_record))
            .collect();
        let mut placement_results = self.log.append_placements(placement_inputs).into_iter();

        for dispatch in valid_dispatches {
            let append_res = placement_results.next().unwrap_or_else(|| {
                PlacementAppendResult::Error("missing placement append result".into())
            });
            let attempt = dispatch.placement_record.attempt;
            let epoch = dispatch.placement_record.epoch;

            match append_res {
                PlacementAppendResult::Committed(outcome) => {
                    stage_trace::emit("placed", dispatch.job_id);
                    let should_send = {
                        let mut state = self.lock_state();
                        if state.shutdown {
                            return;
                        }
                        let now = Instant::now();
                        let mut send = false;
                        if let Some(job) = state.jobs.get_mut(&dispatch.job_id)
                            && let Some(active) = job.active_placement.as_mut()
                            && active.worker_id == dispatch.worker_id
                            && active.lease_term == dispatch.lease_term
                            && active.attempt == attempt
                            && active.epoch == epoch
                        {
                            active.committing = false;
                            job.last_committed_placement =
                                Some((dispatch.worker_id, attempt, epoch));
                            if outcome.next_epoch > job.next_epoch {
                                job.next_epoch = outcome.next_epoch;
                            }
                            job.consecutive_failures = 0;
                            job.retry_after = None;
                            send = !state.shutdown
                                && state.workers.get(&dispatch.worker_id).is_some_and(|w| {
                                    w.lease_term == dispatch.lease_term && now < w.lease_expires_at
                                });
                        }
                        state.prune_superseded_pending_exits(dispatch.job_id, epoch);
                        self.commit_cv.notify_all();
                        send
                    };

                    updated_workers.insert(dispatch.worker_id);
                    if let Some(ref billing) = self.billing {
                        billing.record_job_started(
                            ActiveBilledJob {
                                job_id: dispatch.job_id,
                                tenant_id: dispatch.spawn_item.tenant_id,
                                worker_id: dispatch.worker_id,
                                attempt,
                                epoch,
                                cpu_millis: dispatch.spawn_item.limits.cpu_millis,
                                memory_mib: dispatch.spawn_item.limits.memory_mib,
                                gpu_count: dispatch.spawn_item.gpu_count,
                            },
                            super::unix_now_ms(),
                        );
                    }
                    if should_send {
                        if let Some(existing) = batches.iter_mut().find(|b| {
                            b.worker_id == dispatch.worker_id
                                && b.lease_term == dispatch.lease_term
                                && b.leader_term == dispatch.leader_term
                        }) {
                            existing.items.push(dispatch.spawn_item);
                        } else {
                            batches.push(WorkerBatch {
                                worker_id: dispatch.worker_id,
                                lease_term: dispatch.lease_term,
                                leader_term: dispatch.leader_term,
                                outbound: dispatch.outbound,
                                items: vec![dispatch.spawn_item],
                            });
                        }
                    }
                }
                PlacementAppendResult::JobNotLive(_) => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::EvictJob,
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::LeaderTermMismatch(_) => {
                    // Refresh authoritative leader_term unconditionally (fixes both
                    // StaleLeaderTerm AND FutureLeaderTerm) before re-queueing with backoff.
                    let refreshed = self.log.ping().ok().map(|(_, term, _)| term);
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::RefreshLeaderTermAndBackoff(refreshed),
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::StaleEpoch { expected_min, .. } => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::AdvanceEpochAndBackoff(expected_min),
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
                PlacementAppendResult::Error(_) => {
                    let summary = self.rollback_failed_commit(
                        dispatch.job_id,
                        dispatch.worker_id,
                        dispatch.lease_term,
                        attempt,
                        epoch,
                        RollbackAction::RestoreAndBackoff,
                    );
                    if let Some(s) = summary {
                        let _ = self.log.register_worker(s);
                    }
                }
            }
        }

        // Refresh worker directory capacity for workers that received committed placements.
        if !updated_workers.is_empty() && !self.is_shutdown() {
            let summaries: Vec<WorkerSummary> = {
                let state = self.lock_state();
                updated_workers
                    .into_iter()
                    .filter_map(|wid| state.worker_summary(wid))
                    .collect()
            };
            for summary in summaries {
                let _ = self.log.register_worker(summary);
            }
        }

        // Enqueue SpawnBatch frames in bounded chunks (`<= MAX_SPAWN_BATCH_ITEMS`) on
        // each worker's non-blocking outbound queue, re-checking live lease and active
        // placement immediately before sending.
        for batch in batches {
            let live_items: Vec<SpawnItem> = {
                let state = self.lock_state();
                let now = Instant::now();
                let worker_live = !state.shutdown
                    && state.workers.get(&batch.worker_id).is_some_and(|w| {
                        w.lease_term == batch.lease_term && now < w.lease_expires_at
                    });
                if !worker_live {
                    Vec::new()
                } else {
                    batch
                        .items
                        .into_iter()
                        .filter(|item| {
                            state.jobs.get(&item.job_id).is_some_and(|j| {
                                j.active_placement.as_ref().is_some_and(|a| {
                                    a.worker_id == batch.worker_id
                                        && a.lease_term == batch.lease_term
                                        && a.attempt == item.attempt
                                        && a.epoch == item.epoch
                                })
                            })
                        })
                        .collect()
                }
            };

            for chunk in live_items.chunks(MAX_SPAWN_BATCH_ITEMS) {
                let msg = WorkerMessage::SpawnBatch(SpawnBatch {
                    leader_term: batch.leader_term,
                    lease_term: batch.lease_term,
                    items: chunk.to_vec(),
                });
                let corr = self.next_correlation_id();
                if batch.outbound.enqueue(&msg, corr).is_err() {
                    // Per safe re-placement rules, do NOT immediately re-place while the
                    // worker's monotonic lease is still live; outbound is already shut down.
                    break;
                }
                for item in chunk {
                    stage_trace::emit("pushed", item.job_id);
                }
            }
        }
    }

    pub(super) fn rollback_failed_commit(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        attempt: Attempt,
        epoch: PlacementEpoch,
        action: RollbackAction,
    ) -> Option<WorkerSummary> {
        let mut state = self.lock_state();
        if state.shutdown {
            return None;
        }
        let summary = rollback_failed_commit_locked(
            &mut state, job_id, worker_id, lease_term, attempt, epoch, action,
        );
        self.commit_cv.notify_all();
        if !state.shutdown {
            self.placement_cv.notify_all();
        }
        summary
    }
}

pub(super) enum RollbackAction {
    EvictJob,
    RestoreWithoutBackoff,
    RestoreAndBackoff,
    RefreshLeaderTermAndBackoff(Option<LeaderTerm>),
    AdvanceEpochAndBackoff(Option<PlacementEpoch>),
}

pub(super) fn rollback_failed_commit_locked(
    state: &mut SchedulerState,
    job_id: JobId,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    attempt: Attempt,
    epoch: PlacementEpoch,
    action: RollbackAction,
) -> Option<WorkerSummary> {
    if let RollbackAction::RefreshLeaderTermAndBackoff(Some(term)) = action {
        state.leader_term = term;
    }

    let matches = state.jobs.get(&job_id).is_some_and(|job| {
        job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == attempt
                && a.epoch == epoch
        })
    });
    if !matches {
        return None;
    }

    let release_res = match action {
        RollbackAction::EvictJob => {
            let removed = state.jobs.remove(&job_id).expect("checked above");
            state.job_last_active_ms.remove(&job_id);
            removed
                .active_placement
                .and_then(|a| a.reserved.then_some(a.reservation_seq))
        }
        RollbackAction::RestoreWithoutBackoff => {
            let job = state.jobs.get_mut(&job_id).expect("checked above");
            let active = job.active_placement.take().expect("checked above");
            restore_uncommitted_counters(job, attempt, epoch, true);
            job.phase = JobPhase::Pending;
            active.reserved.then_some(active.reservation_seq)
        }
        RollbackAction::RestoreAndBackoff | RollbackAction::RefreshLeaderTermAndBackoff(_) => {
            let job = state.jobs.get_mut(&job_id).expect("checked above");
            let active = job.active_placement.take().expect("checked above");
            restore_uncommitted_counters(job, attempt, epoch, true);
            apply_retry_backoff(job);
            job.phase = JobPhase::Pending;
            active.reserved.then_some(active.reservation_seq)
        }
        RollbackAction::AdvanceEpochAndBackoff(expected_min) => {
            let job = state.jobs.get_mut(&job_id).expect("checked above");
            let active = job.active_placement.take().expect("checked above");
            restore_uncommitted_counters(job, attempt, epoch, false);
            if let Some(min_epoch) = expected_min
                && min_epoch > job.next_epoch
            {
                job.next_epoch = min_epoch;
            }
            apply_retry_backoff(job);
            job.phase = JobPhase::Pending;
            active.reserved.then_some(active.reservation_seq)
        }
    };

    let summary = release_res
        .and_then(|res_seq| state.release_active_reservation(worker_id, res_seq, job_id));
    if !matches!(action, RollbackAction::EvictJob) {
        state.enqueue_pending_back(job_id);
    }
    summary
}

pub(super) fn restore_uncommitted_counters(
    job: &mut TrackedJob,
    attempt: Attempt,
    epoch: PlacementEpoch,
    restore_epoch: bool,
) {
    if job.next_attempt == attempt.0.saturating_add(1) {
        job.next_attempt = attempt.0;
    }
    if restore_epoch && job.next_epoch.0 == epoch.0.saturating_add(1) {
        job.next_epoch = epoch;
    }
}

pub(super) fn compute_retry_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(10);
    let ms = INITIAL_RETRY_BACKOFF_MS
        .saturating_mul(1u64 << shift)
        .min(MAX_RETRY_BACKOFF_MS);
    Duration::from_millis(ms)
}

pub(super) fn apply_retry_backoff(job: &mut TrackedJob) {
    job.consecutive_failures = job.consecutive_failures.saturating_add(1);
    job.retry_after = Some(Instant::now() + compute_retry_backoff(job.consecutive_failures));
}

pub(super) struct ConnSlotGuard {
    pub(super) active_connections: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.active_connections;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        cv.notify_all();
    }
}

pub(super) struct SocketRegistryGuard {
    pub(super) sock_id: u64,
    pub(super) shared: Arc<SchedulerShared>,
}

impl Drop for SocketRegistryGuard {
    fn drop(&mut self) {
        let mut sockets = self
            .shared
            .open_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sockets.remove(&self.sock_id);
    }
}

pub(super) fn stop_shared(shared: &SchedulerShared) {
    shared.stop.store(true, Ordering::Release);
    shared.log.signal_shutdown();

    let (outbounds, rpcs) = {
        let mut state = shared.lock_state();
        state.shutdown = true;
        let outbounds: Vec<Arc<WorkerOutbound>> = state
            .workers
            .values()
            .map(|w| Arc::clone(&w.outbound))
            .collect();
        let cancels: Vec<Arc<ReplySlot<CancelStatus>>> = state
            .pending_cancels
            .values()
            .map(|p| Arc::clone(&p.slot))
            .collect();
        let drains: Vec<Arc<ReplySlot<DrainResponse>>> =
            state.pending_drains.values().cloned().collect();
        let terminates: Vec<Arc<ReplySlot<TerminateResponse>>> =
            state.pending_terminates.values().cloned().collect();
        (
            outbounds,
            DisconnectedRpcs {
                cancels,
                drains,
                terminates,
            },
        )
    };

    shared.placement_cv.notify_all();
    shared.commit_cv.notify_all();
    shared.lease_cv.notify_all();
    for outbound in outbounds {
        outbound.shutdown();
    }

    // Shut down EVERY open accepted socket (pre-handshake silent peers, RVSC clients,
    // and RVSP worker sessions) so connection threads exit promptly without hanging.
    let sockets: Vec<TcpStream> = {
        let guard = shared
            .open_sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.values().filter_map(|s| s.try_clone().ok()).collect()
    };
    for sock in sockets {
        let _ = sock.shutdown(Shutdown::Both);
    }

    rpcs.notify_all();
}
