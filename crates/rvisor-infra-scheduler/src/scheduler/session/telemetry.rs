//! Telemetry reconciliation and monotonic worker lease renewal handling.

use std::panic::Location;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    ExitReason, JobActivitySample, LeaseRenewRequest, LeaseRenewResponse, LeaseTerm, WorkerId,
    WorkerMessage, format_worker_id,
};

use crate::billing::ActiveBilledJob;
use crate::reservations::{TelemetryReconcileOutcome, WorkerTelemetryBatch};
use crate::wire::WorkerOutbound;

use super::super::SLOW_RENEWAL_PATH;
use super::super::exit_pipeline::{claim_scheduler_exits, commit_exit, placement_exit};
use super::super::shared::SchedulerShared;
use super::super::state::{ExclusionKind, JobPhase};

pub(in crate::scheduler) fn apply_telemetry_internal(
    shared: &SchedulerShared,
    batch: WorkerTelemetryBatch,
    pending_exits_count: u32,
    frame_seq: Option<u64>,
    job_activity: &[JobActivitySample],
) -> TelemetryReconcileOutcome {
    let billing_worker_id = batch.worker_id;
    let billing_observed_at_ms = batch.observed_at_ms;
    let (outcome, updated_summary, stale_exits, billed_jobs, accepted_activity) = {
        let reconcile_prior = batch.active_jobs == 0 && pending_exits_count == 0;
        let mut state = if reconcile_prior {
            shared.after_worker_exits(batch.worker_id, |term| term < batch.lease_term)
        } else {
            shared.lock_state()
        };
        if state.shutdown {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        }
        let Some(current_lt) = state.workers.get(&batch.worker_id).map(|w| w.lease_term) else {
            return TelemetryReconcileOutcome::IgnoredStaleLease;
        };
        let outcome = state.reservations.reconcile_telemetry(&batch, current_lt);
        if matches!(outcome, TelemetryReconcileOutcome::Applied { .. }) {
            let effective_draining = if let Some(w) = state.workers.get_mut(&batch.worker_id) {
                if frame_seq.is_some_and(|seq| seq < w.last_renew_frame_seq) {
                    w.draining
                } else {
                    w.draining = batch.draining;
                    batch.draining
                }
            } else {
                batch.draining
            };
            state.worker_table.apply_telemetry_snapshot(
                batch.worker_id,
                batch.observed_at_ms,
                batch.free_cpu_millis,
                batch.free_memory_mib,
                batch.active_jobs,
                effective_draining,
                batch.reclaim_notice_ms,
            );

            // Clear transient `NoCapacity` exclusions early when fresh telemetry shows
            // sufficient free capacity for the job (`Issue #521`). Never clear `InvalidSpec`.
            if !effective_draining {
                let (free_cpu, free_mem, _) = state.reservations.apply_to_capacity(
                    batch.worker_id,
                    batch.free_cpu_millis,
                    batch.free_memory_mib,
                    batch.active_jobs,
                );
                for job in state.jobs.values_mut() {
                    if job.phase != JobPhase::Pending || job.exiting {
                        continue;
                    }
                    if job
                        .excluded_workers
                        .get(&batch.worker_id)
                        .is_some_and(|e| e.kind == ExclusionKind::NoCapacity)
                        && free_cpu >= job.request.cpu_millis
                        && free_mem >= job.request.memory_mib
                    {
                        job.excluded_workers.remove(&batch.worker_id);
                        job.all_excluded_since = None;
                    }
                }
            }

            // Reconcile prior-term placements when a rejoined worker reports zero active jobs
            // and zero pending exits (e.g. lost journal after restart, `Issue #520`).
            let mut exits = Vec::new();
            if reconcile_prior {
                for (&job_id, job) in state.jobs.iter_mut() {
                    if job.exiting {
                        continue;
                    }
                    let Some(a) = job.active_placement.as_ref() else {
                        continue;
                    };
                    if a.worker_id == batch.worker_id
                        && a.lease_term < batch.lease_term
                        && !a.committing
                    {
                        let reason = if a.ready {
                            ExitReason::Killed
                        } else {
                            ExitReason::Failed
                        };
                        let rec = placement_exit(job_id, a, reason);
                        let msg = (reason == ExitReason::Failed).then(|| {
                            format!(
                                "worker {} rejoined under lease {} with zero active jobs",
                                format_worker_id(batch.worker_id),
                                batch.lease_term.0
                            )
                        });
                        job.exiting = true;
                        exits.push((rec, msg));
                    }
                }
            }

            let billed_jobs: Vec<ActiveBilledJob> = if shared.billing.is_some() {
                state
                    .jobs
                    .iter()
                    .filter_map(|(&job_id, job)| {
                        if job.exiting {
                            return None;
                        }
                        let active = job.active_placement.as_ref()?;
                        if active.committing {
                            return None;
                        }
                        Some(ActiveBilledJob {
                            job_id,
                            tenant_id: job.request.tenant_id,
                            worker_id: active.worker_id,
                            attempt: active.attempt,
                            epoch: active.epoch,
                            cpu_millis: job.request.cpu_millis,
                            memory_mib: job.request.memory_mib,
                            gpu_count: job.request.gpu_count,
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let mut accepted_activity = Vec::new();
            for &sample in job_activity {
                if sample.last_active_ms == 0 {
                    continue;
                }
                let placed_here = state.jobs.get(&sample.job_id).is_some_and(|job| {
                    !job.exiting
                        && job
                            .active_placement
                            .as_ref()
                            .is_some_and(|a| a.worker_id == batch.worker_id)
                });
                if !placed_here {
                    continue;
                }
                let entry = state.job_last_active_ms.entry(sample.job_id).or_insert(0);
                if sample.last_active_ms > *entry {
                    *entry = sample.last_active_ms;
                    accepted_activity.push(JobActivitySample {
                        job_id: sample.job_id,
                        last_active_ms: *entry,
                    });
                }
            }

            let summary = state.worker_summary(batch.worker_id);
            shared.placement_cv.notify_all();
            (
                outcome,
                summary,
                claim_scheduler_exits(shared, &mut state, exits),
                billed_jobs,
                accepted_activity,
            )
        } else {
            (outcome, None, Vec::new(), Vec::new(), Vec::new())
        }
    };
    if !accepted_activity.is_empty() && !shared.is_shutdown() {
        let sink = shared
            .job_activity_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink(&accepted_activity);
        }
    }
    if let Some(ref billing) = shared.billing
        && matches!(outcome, TelemetryReconcileOutcome::Applied { .. })
        && !billed_jobs.is_empty()
        && !shared.is_shutdown()
    {
        match billing.process_worker_heartbeat(
            billing_worker_id,
            billing_observed_at_ms,
            &billed_jobs,
            Instant::now(),
        ) {
            Ok(report) if !report.actions.is_empty() => {
                shared.dispatch_preemption_actions(report.actions);
            }
            Ok(_) => {}
            Err(err) => {
                shared.diagnostics.send(format!(
                    "rvisor-infra-scheduler: quota heartbeat debit error for worker {}: {err}",
                    format_worker_id(billing_worker_id)
                ));
            }
        }
    }
    if let Some(summary) = updated_summary
        && !shared.is_shutdown()
    {
        let _ = shared.log.register_worker(summary);
    }
    for (flight, rec, msg) in stale_exits {
        commit_exit(flight, rec, msg, false);
    }
    outcome
}

/// Renews only the live lease of this session's current term, and never one that has lapsed here.
///
/// The worker counts its new lease from the moment it sent this request and fences
/// `fence_margin_ms` before it ends; the scheduler counts from the later moment it handles the
/// request and frees the lease only after the full `lease_duration_ms`, so the scheduler's view
/// always ends after the worker has fenced, never before.
pub(in crate::scheduler) fn handle_lease_renew_request(
    shared: &SchedulerShared,
    worker_id: WorkerId,
    lease_term: LeaseTerm,
    frame_seq: u64,
    outbound: &WorkerOutbound,
    correlation_id: u64,
    req: LeaseRenewRequest,
) {
    let asked = Instant::now();
    #[cfg(test)]
    if let Some(started) = &shared.stall_started {
        let _ = started.send(asked);
    }
    let slow_wait;
    let renewed = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let waited = now.duration_since(asked);
        slow_wait = (waited >= SLOW_RENEWAL_PATH).then(|| {
            let (since, site) = state.taken;
            (waited, now.duration_since(since), site)
        });
        state.taken = (now, Location::caller());
        let expires_at = now.checked_add(Duration::from_millis(shared.lease_duration_ms));
        let worker = state.workers.get_mut(&worker_id).filter(|w| {
            req.worker_id == worker_id
                && req.current_lease_term == lease_term
                && w.lease_term == lease_term
                && !w.lease_reap_signaled
                && now < w.lease_expires_at
        });
        match (worker, expires_at) {
            (Some(worker), Some(expires_at)) => {
                worker.lease_expires_at = expires_at;
                worker.last_renew_frame_seq = frame_seq;
                let draining_changed = worker.draining != req.draining;
                worker.draining = req.draining;
                state
                    .worker_table
                    .set_lease_expires_at(worker_id, expires_at);
                state.extend_session_lease(worker_id, lease_term, expires_at);
                if draining_changed {
                    state.worker_table.set_draining(worker_id, req.draining);
                    if !req.draining {
                        shared.placement_cv.notify_all();
                    }
                }
                Some(
                    draining_changed
                        .then(|| state.worker_summary(worker_id))
                        .flatten(),
                )
            }
            _ => None,
        }
    };
    let reply = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
        worker_id: req.worker_id,
        lease_term,
        lease_duration_ms: shared.lease_duration_ms,
        fence_margin_ms: shared.fence_margin_ms,
        accepted: renewed.is_some(),
    });
    let _ = outbound.enqueue_urgent(&reply, correlation_id);
    if let Some((waited, age, site)) = slow_wait {
        shared.diagnostics.send(format!(
            "rvisor-infra-scheduler: worker {worker_id}: a lease renewal waited {waited:?} for the scheduler's state; its last recorded acquisition was {age:?} earlier at {site}"
        ));
    }
    if let Some(Some(summary)) = renewed {
        let _ = shared.log.register_worker(summary);
    }
}
