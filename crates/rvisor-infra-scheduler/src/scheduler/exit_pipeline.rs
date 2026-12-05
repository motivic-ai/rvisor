//! Scoped worker exit pipeline, in-flight exit fencing, and departed-placement cleanup.

use std::sync::{Condvar, Mutex};
use std::time::Instant;

use rvisor_infra_log::{ReadyReport, stage_trace, validate_exit_result_for};
use rvisor_protocol::{
    BlobId, ExitReason, ExitRecord, ExitReport, JobId, JobKind, JobRuntime, LeaderTerm, LeaseTerm,
    RECORD_VERSION, TerminateResponse, WorkerId, WorkerMessage, format_worker_id,
};

use crate::log_handle::{ExitAppendResult, ExitWrite};
use crate::wire::WorkerOutbound;

use super::session::handle_terminate_response;
use super::shared::SchedulerShared;
use super::state::{ActivePlacement, JobPhase, SchedulerState};
use super::unix_ms;

pub(super) enum SessionItem<'a> {
    Exit(u64, ExitRecord, ExitWrite<'a>, ExitFlight<'a>),
    Reply(u64, TerminateResponse),
}

#[derive(Default)]
pub(super) struct PipelineState<'a> {
    pub(super) queued: Vec<SessionItem<'a>>,
    // Includes the finisher's take until its last ack has been enqueued.
    pub(super) outstanding: usize,
    pub(super) closed: bool,
}

#[derive(Default)]
pub(super) struct ExitPipeline<'a> {
    pub(super) state: Mutex<PipelineState<'a>>,
    pub(super) changed: Condvar,
}

pub(super) struct ClosePipeline<'p, 'a>(pub(super) &'p ExitPipeline<'a>);

impl Drop for ClosePipeline<'_, '_> {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum PipelineEvent {
    Blocked(usize),
    Fenced(JobId),
    Skipped(JobId),
    BeforeWait(u64),
    BeforeAcks(u64),
}

#[cfg(test)]
impl SchedulerShared {
    pub(super) fn pipeline_event(&self, event: PipelineEvent) {
        if let Some(hook) = &self.pipeline_event {
            hook(event);
        }
    }
}

impl<'a> ExitPipeline<'a> {
    pub(super) fn until(
        &self,
        _shared: &SchedulerShared,
        ready: impl Fn(&PipelineState<'a>) -> bool,
    ) -> bool {
        let state = self.state.lock().unwrap();
        let state = self
            .changed
            .wait_while(state, |s| {
                let blocked = !s.closed && !ready(s);
                #[cfg(test)]
                if blocked {
                    _shared.pipeline_event(PipelineEvent::Blocked(s.outstanding));
                }
                blocked
            })
            .unwrap();
        !state.closed
    }

    pub(super) fn push(&self, item: SessionItem<'a>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed || (matches!(&item, SessionItem::Reply(..)) && state.outstanding == 0) {
            return false;
        }
        state.outstanding += 1;
        state.queued.push(item);
        self.changed.notify_one();
        true
    }

    pub(super) fn finish(
        &self,
        shared: &SchedulerShared,
        outbound: &WorkerOutbound,
        worker: WorkerId,
        lease: LeaseTerm,
    ) {
        let mut items = Vec::new();
        loop {
            let state = self.state.lock().unwrap();
            let mut state = self
                .changed
                .wait_while(state, |s| s.queued.is_empty() && !s.closed)
                .unwrap();
            if state.queued.is_empty() {
                return;
            }
            std::mem::swap(&mut items, &mut state.queued);
            drop(state);
            let n = items.len();
            finish_session_items(shared, outbound, worker, lease, &mut items);
            self.state.lock().unwrap().outstanding -= n;
            self.changed.notify_all();
        }
    }
}

pub(super) fn finish_session_items(
    shared: &SchedulerShared,
    outbound: &WorkerOutbound,
    worker: WorkerId,
    lease: LeaseTerm,
    items: &mut Vec<SessionItem<'_>>,
) {
    let exits = items
        .iter()
        .filter(|item| matches!(item, SessionItem::Exit(..)))
        .count();
    let mut wait = ExitWrite::waiter(exits);
    let mut acks = Vec::new();
    let enqueue = |acks: &mut Vec<(WorkerMessage, u64)>| {
        #[cfg(test)]
        if let Some((_, corr)) = acks.first() {
            shared.pipeline_event(PipelineEvent::BeforeAcks(*corr));
        }
        let _ = outbound.enqueue_all(acks);
        acks.clear();
    };
    for item in items.drain(..) {
        match item {
            SessionItem::Exit(corr, rec, write, flight) => {
                #[cfg(test)]
                shared.pipeline_event(PipelineEvent::BeforeWait(corr));
                if finish_exit(flight, rec, wait(write), None) {
                    acks.push((
                        WorkerMessage::ExitAck {
                            job_id: rec.job_id,
                            attempt: rec.attempt,
                            epoch: rec.epoch,
                        },
                        corr,
                    ));
                }
            }
            SessionItem::Reply(corr, resp) => {
                enqueue(&mut acks);
                handle_terminate_response(shared, worker, lease, corr, resp);
            }
        }
    }
    enqueue(&mut acks);
}

/// The record and result to commit for a worker's exit report, if any.
pub(super) fn exit_to_commit(
    flight: &ExitFlight<'_>,
    report: ExitReport,
) -> Option<(ExitRecord, Option<BlobId>)> {
    let shared = flight.shared;
    let mut rec = report.record;
    let mut result = (!report.result.is_zero()).then_some(report.result);

    let mut tracked_pair = flight.tracked;
    let mut lookup_kind_runtime = || -> Option<(JobKind, JobRuntime)> {
        if let Some(pair) = tracked_pair {
            return Some(pair);
        }
        match shared.log.query_job(rec.job_id) {
            Ok(status) => {
                let request = status.create_request?;
                let pair = (request.kind, request.runtime);
                tracked_pair = Some(pair);
                Some(pair)
            }
            Err(err) => {
                shared.diagnostics.send(format!(
                    "rvisor-infra-scheduler: failed to look up job {} during exit commit: {err}",
                    rec.job_id
                ));
                None
            }
        }
    };

    // An image build and a Vivid job are never moved; record a `Moved` report for one as
    // `Failed` with exit code `-1` and no result so it commits, releases capacity, and acks.
    if rec.reason == ExitReason::Moved {
        let (kind, runtime) = lookup_kind_runtime()?;
        if kind == JobKind::ImageBuild || runtime == JobRuntime::Vivid {
            shared.diagnostics.send(format!(
                "rvisor-infra-scheduler: recording ExitReason::Moved as Failed for non-checkpointable job {} from worker {}",
                rec.job_id,
                format_worker_id(rec.worker_id)
            ));
            rec.reason = ExitReason::Failed;
            rec.exit_code = -1;
            result = None;
        }
    }

    // Malformed exit result payload (#1366): for `ImageBuild`, downgrade the terminal exit
    // to `Failed` without a result so it commits cleanly in the log and sends `ExitAck`
    // instead of looping forever in the worker's exit outbox.
    if let Err(reason) = validate_exit_result_for(JobKind::ImageBuild, rec.reason, result) {
        let (kind, _) = lookup_kind_runtime()?;
        if kind == JobKind::ImageBuild {
            shared.diagnostics.send(format!(
                "rvisor-infra-scheduler: downgrading ImageBuild job {} exit with malformed result ({reason}) from worker {} to Failed",
                rec.job_id,
                format_worker_id(rec.worker_id)
            ));
            rec.reason = ExitReason::Failed;
            rec.exit_code = -1;
            result = None;
        } else {
            shared.diagnostics.send(format!(
                "rvisor-infra-scheduler: dropping unusable exit result for {} ({reason}): appending exit without result",
                rec.job_id
            ));
            result = None;
        }
    }

    Some((rec, result))
}

pub(super) struct ExitFlight<'a> {
    pub(super) shared: &'a SchedulerShared,
    pub(super) job: JobId,
    pub(super) term: LeaderTerm,
    pub(super) tracked: Option<(JobKind, JobRuntime)>,
}

impl Drop for ExitFlight<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.lock_state();
        state.exits_in_flight.remove(&self.job);
        self.shared.commit_cv.notify_all();
        if !state.shutdown
            && state
                .jobs
                .get(&self.job)
                .is_some_and(|j| j.phase == JobPhase::Pending)
        {
            self.shared.placement_cv.notify_all();
        }
    }
}

pub(super) fn submit_exit<'a>(
    shared: &'a SchedulerShared,
    state: &mut SchedulerState,
    job: JobId,
) -> ExitFlight<'a> {
    let inserted = state.exits_in_flight.insert(job);
    debug_assert!(inserted, "duplicate exit in flight for {job}");
    ExitFlight {
        shared,
        job,
        term: state.leader_term,
        tracked: state
            .jobs
            .get(&job)
            .map(|j| (j.request.kind, j.request.runtime)),
    }
}

impl<'a> ExitFlight<'a> {
    pub(super) fn write(&self, mut rec: ExitRecord, result: Option<BlobId>) -> ExitWrite<'a> {
        let shared = self.shared;
        let kind = self.tracked.map(|(kind, _)| kind);
        let result = if let Some(kind) = kind {
            match validate_exit_result_for(kind, rec.reason, result) {
                Ok(()) => result,
                Err(reason) if kind == JobKind::ImageBuild => {
                    shared.diagnostics.send(format!(
                        "rvisor-infra-scheduler: downgrading ImageBuild job {} exit with malformed result ({reason}) from worker {} to Failed",
                        rec.job_id,
                        format_worker_id(rec.worker_id)
                    ));
                    rec.reason = ExitReason::Failed;
                    rec.exit_code = -1;
                    None
                }
                Err(reason) => {
                    shared.diagnostics.send(format!(
                        "rvisor-infra-scheduler: dropping unusable exit result for {} ({}): appending exit without result",
                        rec.job_id, reason
                    ));
                    None
                }
            }
        } else {
            result
        };

        shared.log.submit_exit(self.term, rec, result)
    }
}

/// Applies the log's answer to one exit to the scheduler's state. Returns whether the worker
/// may retire the exit from its outbox.
pub(super) fn finish_exit(
    flight: ExitFlight<'_>,
    rec: ExitRecord,
    append_res: ExitAppendResult,
    retry: Option<(Option<String>, bool)>,
) -> bool {
    let shared = flight.shared;
    let (should_ack, updated_summary) = match append_res {
        ExitAppendResult::Recorded { log_index, .. } => {
            stage_trace::emit("exit_committed", rec.job_id);
            let summary = {
                let mut state = shared.lock_state();
                state.remove_pending_exit(rec.job_id, rec.epoch);
                let mut released: Option<(WorkerId, Option<u64>)> = None;
                let should_remove = state.jobs.get(&rec.job_id).is_some_and(|job| {
                    let placement_matches = job.active_placement.as_ref().is_some_and(|a| {
                        a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                    });
                    // Only touch/evict `job` if this exit matches the tracked active
                    // placement OR has a strictly newer `log_index` than the tracked
                    // incarnation (never clobber a newer `CreateMode::Resume`!).
                    placement_matches || log_index > job.create_log_index
                });

                if should_remove && let Some(removed) = state.jobs.remove(&rec.job_id) {
                    state.job_last_active_ms.remove(&rec.job_id);
                    if let Some(active) = removed.active_placement
                        && active.reserved
                    {
                        released = Some((active.worker_id, active.reservation_seq));
                    }
                    shared.commit_cv.notify_all();
                }

                let summary = released.and_then(|(wid, res_seq)| {
                    state.release_active_reservation(wid, res_seq, rec.job_id)
                });
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                summary
            };
            (true, summary)
        }
        ExitAppendResult::Deduplicated { .. } => {
            // Only evict/release if the exact exited placement is somehow still tracked;
            // never double-free and never clobber a newer resumed incarnation.
            let summary = {
                let mut state = shared.lock_state();
                state.remove_pending_exit(rec.job_id, rec.epoch);
                let matches = state.jobs.get(&rec.job_id).is_some_and(|job| {
                    job.active_placement.as_ref().is_some_and(|a| {
                        a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                    }) || job.last_committed_placement
                        == Some((rec.worker_id, rec.attempt, rec.epoch))
                });
                if matches && let Some(removed) = state.jobs.remove(&rec.job_id) {
                    state.job_last_active_ms.remove(&rec.job_id);
                    shared.commit_cv.notify_all();
                    let summary = removed.active_placement.and_then(|a| {
                        a.reserved
                            .then_some((a.worker_id, a.reservation_seq))
                            .and_then(|(wid, res_seq)| {
                                state.release_active_reservation(wid, res_seq, rec.job_id)
                            })
                    });
                    if summary.is_some() {
                        shared.placement_cv.notify_all();
                    }
                    summary
                } else {
                    None
                }
            };
            (true, summary)
        }
        ExitAppendResult::NonTerminalMoved { .. } => {
            let summary = {
                let mut state = shared.lock_state();
                let release_res = state.jobs.get_mut(&rec.job_id).and_then(|job| {
                    job.active_placement.as_mut().and_then(|a| {
                        if a.worker_id == rec.worker_id
                            && a.attempt == rec.attempt
                            && a.epoch == rec.epoch
                            && a.reserved
                        {
                            a.reserved = false;
                            Some(a.reservation_seq)
                        } else {
                            None
                        }
                    })
                });
                let summary = release_res.and_then(|res_seq| {
                    state.release_active_reservation(rec.worker_id, res_seq, rec.job_id)
                });
                if summary.is_some() {
                    shared.placement_cv.notify_all();
                }
                summary
            };
            (true, summary)
        }
        ExitAppendResult::StalePlacement => {
            // Obsolete attempt/epoch: ack so worker retires its outbox entry cleanly without
            // disturbing newer live placements. If this was a scheduler-initiated exit for the
            // exact placement still marked `exiting`, clean up its tracked entry and reservation.
            let summary = {
                let mut state = shared.lock_state();
                state.remove_pending_exit(rec.job_id, rec.epoch);
                let evict_exiting = state.jobs.get(&rec.job_id).is_some_and(|job| {
                    job.exiting
                        && (job.active_placement.as_ref().is_some_and(|a| {
                            a.worker_id == rec.worker_id
                                && a.attempt == rec.attempt
                                && a.epoch == rec.epoch
                        }) || job.last_committed_placement
                            == Some((rec.worker_id, rec.attempt, rec.epoch)))
                });
                if evict_exiting && let Some(removed) = state.jobs.remove(&rec.job_id) {
                    state.job_last_active_ms.remove(&rec.job_id);
                    shared.commit_cv.notify_all();
                    let summary = removed.active_placement.and_then(|a| {
                        a.reserved
                            .then_some((a.worker_id, a.reservation_seq))
                            .and_then(|(wid, res_seq)| {
                                state.release_active_reservation(wid, res_seq, rec.job_id)
                            })
                    });
                    if summary.is_some() {
                        shared.placement_cv.notify_all();
                    }
                    summary
                } else {
                    None
                }
            };
            (true, summary)
        }
        ExitAppendResult::StaleLeaderTerm => {
            if let Ok((_, term, _)) = shared.log.ping() {
                let mut state = shared.lock_state();
                state.leader_term = term;
            }
            (false, None)
        }
        ExitAppendResult::Error(_) => (false, None),
    };

    if should_ack && let Some(ref billing) = shared.billing {
        billing.record_job_exited(rec.job_id, rec.attempt);
    }
    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    if !should_ack
        && !shared.is_shutdown()
        && let Some((message, reported)) = retry
    {
        shared
            .lock_state()
            .enqueue_pending_exit(rec, message, reported, Instant::now());
    }
    drop(flight);
    should_ack
}

pub(super) fn claim_scheduler_exits<'a>(
    shared: &'a SchedulerShared,
    state: &mut SchedulerState,
    exits: impl IntoIterator<Item = (ExitRecord, Option<String>)>,
) -> Vec<(ExitFlight<'a>, ExitRecord, Option<String>)> {
    exits
        .into_iter()
        .map(|(rec, msg)| (submit_exit(shared, state, rec.job_id), rec, msg))
        .collect()
}

pub(super) fn commit_exit(
    flight: ExitFlight<'_>,
    rec: ExitRecord,
    message: Option<String>,
    reported: bool,
) {
    let shared = flight.shared;
    let ready_reported = if !reported && let Some(ref message) = message {
        let report = ReadyReport {
            job_id: rec.job_id,
            attempt: rec.attempt,
            epoch: rec.epoch,
            ready: false,
            control_endpoint: String::new(),
            error_code: rec.exit_code,
            error_message: message.clone(),
        };
        shared.log.report_ready(report).is_ok()
    } else {
        true
    };

    let answer = flight.write(rec, None).wait();
    finish_exit(flight, rec, answer, Some((message, ready_reported)));
}

pub(super) fn retry_pending_exits(shared: &SchedulerShared) {
    let keys: Vec<_> = shared.lock_state().pending_exits.keys().copied().collect();
    let now = Instant::now();
    for key @ (job_id, epoch) in keys {
        let (flight, entry) = {
            let mut state = shared.lock_state();
            if state.shutdown {
                return;
            }
            if state.exits_in_flight.contains(&job_id) {
                #[cfg(test)]
                shared.pipeline_event(PipelineEvent::Skipped(job_id));
                continue;
            }
            if state.jobs.get(&job_id).is_some_and(|job| {
                job.active_placement
                    .as_ref()
                    .is_some_and(|a| a.epoch > epoch)
                    || job
                        .last_committed_placement
                        .is_some_and(|(_, _, e)| e > epoch)
            }) {
                state.remove_pending_exit(job_id, epoch);
                continue;
            }
            let Some(entry) = state
                .pending_exits
                .get(&key)
                .filter(|e| e.retry_after <= now)
                .cloned()
            else {
                continue;
            };
            (submit_exit(shared, &mut state, job_id), entry)
        };
        commit_exit(
            flight,
            entry.record,
            entry.ready_failure_message,
            entry.ready_reported,
        );
    }
}

pub(super) fn placement_exit(job_id: JobId, a: &ActivePlacement, reason: ExitReason) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason,
        worker_id: a.worker_id,
        epoch: a.epoch,
        attempt: a.attempt,
        exit_code: -1,
        exited_at_unix_ms: unix_ms(),
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

pub(super) fn finish_departed_placements(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
) {
    let exits = {
        let mut state = shared.after_worker_exits(worker_id, |term| term <= lease_term);
        if state.shutdown
            || state
                .latest_session
                .get(&worker_id)
                .is_some_and(|&term| term > lease_term)
        {
            return;
        }
        let mut out = Vec::new();
        for (&job_id, job) in state.jobs.iter_mut() {
            if job.exiting {
                continue;
            }
            let Some(a) = job.active_placement.as_ref() else {
                continue;
            };
            if a.worker_id == worker_id && a.lease_term <= lease_term && !a.committing {
                let reason = if a.ready {
                    ExitReason::Killed
                } else {
                    ExitReason::Failed
                };
                let msg = (reason == ExitReason::Failed).then(|| {
                    format!(
                        "worker {} departed before the spawn finished",
                        format_worker_id(worker_id)
                    )
                });
                out.push((placement_exit(job_id, a, reason), msg));
                job.exiting = true;
            }
        }
        claim_scheduler_exits(shared, &mut state, out)
    };
    for (flight, rec, msg) in exits {
        commit_exit(flight, rec, msg, false);
    }
}
