//! Worker message dispatch and spawn/cancel/drain/terminate reply handlers.

use std::sync::Arc;
use std::time::Instant;

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ReadyReport, stage_trace};
use rvisor_protocol::{
    AdmitDecision, CancelResponse, CancelStatus, DrainResponse, ExitReason, GpuClass, GpuKind,
    HostProbe, LeaderTerm, LeaseTerm, ReadyOutcome, RefusalReason, SpawnAdmitReply,
    SpawnReadyEvent, TerminateResponse, WorkerId, WorkerMessage, format_worker_id,
};

/// Warden control error code for GPU hardware/driver mismatch (`rvisor_warden_control::error_codes::GPU_HARDWARE_MISMATCH`).
const GPU_HARDWARE_MISMATCH_CODE: i32 = -17;

fn select_worker_gpu_class(
    probe: &HostProbe,
    gpu_kind: GpuKind,
    gpu_count: u16,
) -> Option<GpuClass> {
    if gpu_count == 0 {
        return None;
    }
    probe
        .gpu_classes
        .iter()
        .find(|slot| {
            slot.count >= gpu_count && (gpu_kind == GpuKind::ANY || gpu_kind.matches(&slot.model))
        })
        .or_else(|| probe.gpu_classes.first())
        .map(|slot| slot.class.clone())
}

use crate::reservations::{ShardWatermark, WorkerTelemetryBatch};

use super::super::exit_pipeline::{commit_exit, placement_exit, submit_exit};
use super::super::shared::{SchedulerShared, apply_retry_backoff};
use super::super::state::{ExclusionKind, JobPhase, ReplySlot};
use super::super::{unix_ms, unix_now_ms};
use super::telemetry::apply_telemetry_internal;

pub(in crate::scheduler) fn handle_worker_message(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    corr: u64,
    frame_seq: u64,
    msg: WorkerMessage,
) {
    match msg {
        WorkerMessage::SpawnAdmitReply(reply) => {
            handle_spawn_admit_reply(shared, worker_id, lease_term, reply);
        }
        WorkerMessage::SpawnReadyEvent(ev) => {
            handle_spawn_ready_event(shared, worker_id, lease_term, ev);
        }
        WorkerMessage::CancelResponse(resp) => {
            handle_cancel_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::DrainResponse(resp) => {
            handle_drain_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::TerminateResponse(resp) => {
            handle_terminate_response(shared, worker_id, lease_term, corr, resp);
        }
        WorkerMessage::TelemetryBatch(tb)
            if tb.worker_id == worker_id && tb.lease_term == lease_term =>
        {
            let batch = WorkerTelemetryBatch {
                worker_id,
                lease_term,
                telemetry_seq: 0,
                observed_at_ms: unix_now_ms(),
                free_cpu_millis: tb.free_cpu_millis,
                free_memory_mib: tb.free_memory_mib,
                active_jobs: tb.active_jobs,
                draining: tb.draining,
                reclaim_notice_ms: if tb.reclaim_notice_received {
                    u32::try_from(tb.reclaim_deadline_ms).unwrap_or(u32::MAX)
                } else {
                    0
                },
                shard_watermarks: tb
                    .watermarks
                    .into_iter()
                    .map(|w| ShardWatermark {
                        shard_id: w.shard_id,
                        last_applied_sequence: w.last_applied_sequence,
                    })
                    .collect(),
            };
            let job_activity = tb.job_activity;
            let _ = apply_telemetry_internal(
                shared,
                batch,
                tb.pending_exits,
                Some(frame_seq),
                &job_activity,
            );
        }
        _ => {
            // Ignore unexpected message directions on an established worker session.
        }
    }
}

pub(in crate::scheduler) fn handle_spawn_admit_reply(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    reply: SpawnAdmitReply,
) {
    let mut updated_summary: Option<WorkerSummary> = None;
    let mut stale_leader_ctx: Option<(LeaderTerm, u64)> = None;
    let mut refused_for_good = None;

    {
        let mut state = shared.after_exit(shared.lock_state(), reply.job_id);
        if state.shutdown {
            return;
        }
        let others: Vec<WorkerId> = match reply.decision {
            AdmitDecision::Refused(RefusalReason::InvalidSpec) => state
                .workers
                .keys()
                .copied()
                .filter(|&w| w != worker_id)
                .collect(),
            _ => Vec::new(),
        };
        let Some(job) = state.jobs.get_mut(&reply.job_id) else {
            return;
        };
        if job.request.request_id != reply.request_id {
            return;
        }
        let matches = job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == reply.attempt
                && !a.committing
        });
        if !matches {
            return;
        }

        match reply.decision {
            AdmitDecision::Admitted => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                }
                job.all_excluded_since = None;
                // Keep permanent InvalidSpec / GPU_HARDWARE_MISMATCH exclusions until Ready so a
                // post-admission ReadyOutcome::Failed(-17) does not ping-pong back to an excluded
                // worker.
                job.excluded_workers
                    .retain(|_, e| e.kind == ExclusionKind::InvalidSpec);
            }
            // No worker will start it: every live worker has refused its spec (a worker also
            // says `InvalidSpec` for a local read error), or the worker tombstoned the placement
            // (expired request, cancelled, or terminated before spawn arrived — issue #522).
            AdmitDecision::Refused(reason)
                if (reason == RefusalReason::InvalidSpec
                    && others.iter().all(|w| {
                        job.excluded_workers
                            .get(w)
                            .is_some_and(|e| e.kind == ExclusionKind::InvalidSpec)
                    }))
                    || reason == RefusalReason::Tombstoned =>
            {
                if !job.exiting
                    && let Some(a) = job
                        .active_placement
                        .as_ref()
                        .filter(|a| !a.admitted && !a.ready)
                {
                    let exit_reason = if reason == RefusalReason::Tombstoned
                        && job.request.deadline_unix_ms > unix_ms()
                    {
                        ExitReason::Killed
                    } else {
                        ExitReason::Failed
                    };
                    let rec = placement_exit(reply.job_id, a, exit_reason);
                    job.exiting = true;
                    refused_for_good =
                        Some((submit_exit(shared, &mut state, rec.job_id), rec, reason));
                }
            }
            AdmitDecision::Refused(reason) => {
                // Safe re-placement invariant: NEVER re-place an already-admitted or
                // ready job on a duplicate/buggy Refused frame!
                if job.exiting
                    || job
                        .active_placement
                        .as_ref()
                        .is_some_and(|a| a.admitted || a.ready)
                {
                    return;
                }

                let active = job.active_placement.take().expect("checked above");
                let create_log_index = job.create_log_index;
                job.phase = JobPhase::Pending;

                if reason != RefusalReason::StaleLeaderTerm {
                    job.retry_after = None;
                }

                let excl_kind = match reason {
                    RefusalReason::NoCapacity => Some(ExclusionKind::NoCapacity),
                    RefusalReason::InvalidSpec => Some(ExclusionKind::InvalidSpec),
                    RefusalReason::StaleLeaderTerm => None,
                    RefusalReason::Draining
                    | RefusalReason::StaleLeaseTerm
                    | RefusalReason::Tombstoned
                    | RefusalReason::UnsupportedBuild => Some(ExclusionKind::Transient),
                };
                if let Some(kind) = excl_kind {
                    state.exclude_worker_for_job(reply.job_id, worker_id, kind, Instant::now());
                }

                // Release capacity regardless of whether the worker rejoined with a
                // newer lease_term (live usage carried over on re-join).
                if active.reserved {
                    updated_summary = state.release_active_reservation(
                        worker_id,
                        active.reservation_seq,
                        reply.job_id,
                    );
                }

                // Only apply session-specific draining/expiry flags if `lease_term` still matches.
                let mut session_matched = false;
                if let Some(worker) = state
                    .workers
                    .get_mut(&worker_id)
                    .filter(|w| w.lease_term == lease_term)
                {
                    if reason == RefusalReason::Draining {
                        worker.draining = true;
                        session_matched = true;
                    }
                    if reason == RefusalReason::StaleLeaseTerm {
                        worker.lease_expires_at = Instant::now();
                        session_matched = true;
                    }
                }
                if session_matched {
                    if reason == RefusalReason::Draining {
                        state.worker_table.set_draining(worker_id, true);
                    }
                    if reason == RefusalReason::StaleLeaseTerm {
                        state
                            .worker_table
                            .set_lease_expires_at(worker_id, Instant::now());
                    }
                    updated_summary = state.worker_summary(worker_id);
                }

                if reason == RefusalReason::StaleLeaderTerm {
                    // Defer re-enqueue until `log.ping()` refreshes `leader_term` so we
                    // never amplify WAL placements against a worker ahead of the log term.
                    stale_leader_ctx = Some((active.leader_term, create_log_index));
                } else {
                    state.enqueue_pending_front(reply.job_id);
                    shared.placement_cv.notify_all();
                }
                shared.commit_cv.notify_all();
            }
        }
    }

    if let Some((flight, rec, reason)) = refused_for_good {
        let msg = format!(
            "worker {} refused the spawn: {reason:?}",
            format_worker_id(worker_id)
        );
        commit_exit(flight, rec, Some(msg), false);
        return;
    }

    if let Some((refused_leader_term, create_log_index)) = stale_leader_ctx {
        let ping_res = shared.log.ping();
        let mut state = shared.lock_state();
        if state.shutdown {
            return;
        }
        let mut advanced_term = false;
        if let Ok((_, log_term, _)) = ping_res {
            state.leader_term = log_term;
            advanced_term = log_term > refused_leader_term;
        }
        if let Some(job) = state.jobs.get_mut(&reply.job_id)
            && job.create_log_index == create_log_index
            && job.phase == JobPhase::Pending
        {
            if advanced_term {
                job.retry_after = None;
                state.enqueue_pending_front(reply.job_id);
            } else {
                // Log did not advance past the term the worker rejected; exclude this
                // worker and apply backoff so we do not loop committing WAL records.
                apply_retry_backoff(job);
                state.exclude_worker_for_job(
                    reply.job_id,
                    worker_id,
                    ExclusionKind::Transient,
                    Instant::now(),
                );
                state.enqueue_pending_back(reply.job_id);
            }
            shared.placement_cv.notify_all();
        }
    }

    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
}

pub(in crate::scheduler) fn handle_spawn_ready_event(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    ev: SpawnReadyEvent,
) {
    let (report, updated_summary, ready_gpu_class): (
        Option<ReadyReport>,
        Option<WorkerSummary>,
        Option<(rvisor_protocol::JobId, GpuClass)>,
    ) = {
        let mut state = shared.lock_state();
        if state.shutdown {
            return;
        }
        let others: Vec<WorkerId> = state
            .workers
            .keys()
            .copied()
            .filter(|&w| w != worker_id)
            .collect();
        let worker_gpu_probe = state.workers.get(&worker_id).map(|w| w.probe.clone());
        let Some(job) = state.jobs.get_mut(&ev.job_id) else {
            return;
        };
        if job.request.request_id != ev.request_id {
            return;
        }
        let matches = job.active_placement.as_ref().is_some_and(|a| {
            a.worker_id == worker_id
                && a.lease_term == lease_term
                && a.attempt == ev.attempt
                && a.epoch == ev.epoch
                && !a.committing
        });
        if !matches {
            // Ignore stale readiness events from superseded attempts, epochs, or leases.
            return;
        }

        match ev.outcome {
            ReadyOutcome::Ready { control_endpoint } => {
                if let Some(active) = job.active_placement.as_mut() {
                    active.admitted = true;
                    active.ready = true;
                    active.control_endpoint = Some(control_endpoint.clone());
                }
                job.all_excluded_since = None;
                job.excluded_workers.clear();
                let gpu_class = worker_gpu_probe.as_ref().and_then(|probe| {
                    select_worker_gpu_class(probe, job.request.gpu_kind, job.request.gpu_count)
                });
                (
                    Some(ReadyReport {
                        job_id: ev.job_id,
                        attempt: ev.attempt,
                        epoch: ev.epoch,
                        ready: true,
                        control_endpoint,
                        error_code: 0,
                        error_message: String::new(),
                    }),
                    None,
                    gpu_class.map(|gc| (ev.job_id, gc)),
                )
            }
            ReadyOutcome::Failed { code, message } => {
                let can_retry_elsewhere = code == GPU_HARDWARE_MISMATCH_CODE
                    && !job.exiting
                    && !job.active_placement.as_ref().is_some_and(|a| a.ready)
                    && others.iter().any(|w| {
                        !job.excluded_workers
                            .get(w)
                            .is_some_and(|e| e.kind == ExclusionKind::InvalidSpec)
                    });
                let release_res = job.active_placement.as_mut().and_then(|active| {
                    if active.reserved {
                        active.reserved = false;
                        Some(active.reservation_seq)
                    } else {
                        None
                    }
                });
                if can_retry_elsewhere {
                    job.active_placement = None;
                    job.phase = JobPhase::Pending;
                    job.retry_after = None;
                    state.exclude_worker_for_job(
                        ev.job_id,
                        worker_id,
                        ExclusionKind::InvalidSpec,
                        Instant::now(),
                    );
                    let summary = release_res.and_then(|res_seq| {
                        state.release_active_reservation(worker_id, res_seq, ev.job_id)
                    });
                    state.enqueue_pending_front(ev.job_id);
                    shared.placement_cv.notify_all();
                    shared.commit_cv.notify_all();
                    (None, summary, None)
                } else {
                    let summary = release_res.and_then(|res_seq| {
                        state.release_active_reservation(worker_id, res_seq, ev.job_id)
                    });
                    if summary.is_some() {
                        shared.placement_cv.notify_all();
                    }
                    (
                        Some(ReadyReport {
                            job_id: ev.job_id,
                            attempt: ev.attempt,
                            epoch: ev.epoch,
                            ready: false,
                            control_endpoint: String::new(),
                            error_code: code,
                            error_message: message,
                        }),
                        summary,
                        None,
                    )
                }
            }
        }
    };

    if let Some((job_id, gpu_class)) = ready_gpu_class {
        let _ = shared.log.record_job_gpu_class(job_id, gpu_class);
    }
    if let Some(report) = report {
        let (job_id, ready) = (report.job_id, report.ready);
        if shared.log.report_ready(report).is_ok() && ready {
            stage_trace::emit("ready_committed", job_id);
        }
    }
    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
}

pub(in crate::scheduler) fn handle_cancel_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: CancelResponse,
) {
    let slots: Vec<Arc<ReplySlot<CancelStatus>>> = {
        let state = shared.lock_state();
        if let Some(pending) = state
            .pending_cancels
            .get(&(worker_id, lease_term, correlation_id))
            && pending.request_id == resp.request_id
            && pending.attempt == resp.attempt
        {
            vec![Arc::clone(&pending.slot)]
        } else {
            // Fallback for mocks that do not echo correlation_id: match strictly on
            // `(worker_id, lease_term, request_id, attempt)`.
            state
                .pending_cancels
                .iter()
                .filter(|((wid, lt, _), pending)| {
                    *wid == worker_id
                        && *lt == lease_term
                        && pending.request_id == resp.request_id
                        && pending.attempt == resp.attempt
                })
                .map(|(_, pending)| Arc::clone(&pending.slot))
                .collect()
        }
    };
    for slot in slots {
        slot.deliver(resp.status);
    }
}

pub(in crate::scheduler) fn handle_drain_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: DrainResponse,
) {
    let (slot, summary) = {
        let mut state = shared.lock_state();
        let summary = if resp.accepted {
            let matched = state
                .workers
                .get_mut(&worker_id)
                .filter(|w| w.lease_term == lease_term)
                .map(|w| {
                    w.draining = true;
                })
                .is_some();
            if matched {
                state.worker_table.set_draining(worker_id, true);
                state.worker_summary(worker_id)
            } else {
                None
            }
        } else {
            None
        };
        let slot = state
            .pending_drains
            .get(&(worker_id, lease_term, correlation_id))
            .cloned();
        (slot, summary)
    };
    if let Some(summary) = summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}

pub(in crate::scheduler) fn handle_terminate_response(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    correlation_id: u64,
    resp: TerminateResponse,
) {
    let slot = {
        let state = shared.lock_state();
        state
            .pending_terminates
            .get(&(worker_id, lease_term, correlation_id))
            .cloned()
    };
    if let Some(slot) = slot {
        slot.deliver(resp);
    }
}
