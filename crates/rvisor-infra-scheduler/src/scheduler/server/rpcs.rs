//! Worker control RPCs on [`SchedulerServer`]: cancel, drain, and terminate.

use std::panic::Location;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, CancelRequest, CancelStatus, DrainRequest, DrainResponse, JobId, LeaseTerm,
    PlacementEpoch, TerminateRequest, TerminateResponse, WorkerId, WorkerMessage,
};

use crate::wire::WorkerOutbound;

use super::super::config::CancelPlacementOutcome;
use super::super::loops::wait_until_deadline_or_stop;
use super::super::state::{ExclusionKind, JobPhase, PendingCancel, ReplySlot};
use super::SchedulerServer;

impl SchedulerServer {
    /// Safely attempt to cancel a job's active placement before re-placement.
    ///
    /// Waits for any in-flight `append_placement` commit to settle first, sends
    /// [`WorkerMessage::CancelRequest`] to the currently assigned worker, and
    /// NEVER re-places a non-refused job unless:
    /// - The worker confirms [`CancelStatus::Cancelled`], OR
    /// - The worker's monotonic lease has expired (`Instant::now() >= lease_expires_at`).
    pub fn cancel_placement(
        &self,
        job_id: JobId,
        timeout: Duration,
    ) -> Result<CancelPlacementOutcome, String> {
        let call_deadline = Instant::now() + timeout;

        enum CancelPlan {
            LeaseAlreadyExpired {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
            },
            DisconnectedLeaseLive {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
                lease_expires_at: Instant,
            },
            SendCancel {
                worker_id: WorkerId,
                lease_term: LeaseTerm,
                attempt: Attempt,
                epoch: PlacementEpoch,
                lease_expires_at: Instant,
                corr: u64,
                outbound: Arc<WorkerOutbound>,
                req: CancelRequest,
                slot: Arc<ReplySlot<CancelStatus>>,
            },
        }

        let plan = {
            let mut state = self.shared.lock_state();
            // Gate behind any in-flight `append_placement` so we never race between
            // `prepare_dispatches` and `execute_dispatches`.
            loop {
                state = self.shared.after_exit(state, job_id);
                if state.shutdown {
                    return Ok(CancelPlacementOutcome::TimedOutLeaseLive);
                }
                let is_committing = state
                    .jobs
                    .get(&job_id)
                    .and_then(|j| j.active_placement.as_ref())
                    .is_some_and(|a| a.committing);
                if !is_committing {
                    break;
                }
                let now = Instant::now();
                if now >= call_deadline {
                    return Ok(CancelPlacementOutcome::TimedOutLeaseLive);
                }
                let (next, _) = self
                    .shared
                    .commit_cv
                    .wait_timeout(state, call_deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
                state.taken = (Instant::now(), Location::caller());
            }

            let now = Instant::now();
            let leader_term = state.leader_term;
            let Some(job) = state.jobs.get(&job_id) else {
                return Ok(CancelPlacementOutcome::NotPlaced);
            };
            let Some(active) = job.active_placement.clone() else {
                return Ok(CancelPlacementOutcome::NotPlaced);
            };
            let request_id = job.request.request_id;
            let deadline_unix_ms = job.request.deadline_unix_ms;

            let lease_expires_at = state
                .session_lease_expires_at(active.worker_id, active.lease_term)
                .unwrap_or(now);
            if now >= lease_expires_at {
                CancelPlan::LeaseAlreadyExpired {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                }
            } else if let Some(worker) = state
                .workers
                .get(&active.worker_id)
                .filter(|w| w.lease_term == active.lease_term)
            {
                let outbound = Arc::clone(&worker.outbound);
                let corr = self.shared.next_correlation_id();
                let slot = ReplySlot::new();
                state.pending_cancels.insert(
                    (active.worker_id, active.lease_term, corr),
                    PendingCancel {
                        request_id,
                        attempt: active.attempt,
                        slot: Arc::clone(&slot),
                    },
                );
                CancelPlan::SendCancel {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                    lease_expires_at,
                    corr,
                    outbound,
                    req: CancelRequest {
                        leader_term,
                        lease_term: active.lease_term,
                        request_id,
                        attempt: active.attempt,
                        deadline_unix_ms,
                    },
                    slot,
                }
            } else {
                CancelPlan::DisconnectedLeaseLive {
                    worker_id: active.worker_id,
                    lease_term: active.lease_term,
                    attempt: active.attempt,
                    epoch: active.epoch,
                    lease_expires_at,
                }
            }
        };

        match plan {
            CancelPlan::LeaseAlreadyExpired {
                worker_id,
                lease_term,
                attempt,
                epoch,
            } => Ok(self.requeue_after_cancel_or_expiry(
                job_id,
                worker_id,
                lease_term,
                attempt,
                epoch,
                CancelPlacementOutcome::LeaseExpiredAndRequeued,
            )),
            CancelPlan::DisconnectedLeaseLive {
                worker_id,
                lease_term,
                attempt,
                epoch,
                lease_expires_at,
            } => {
                // Worker is gone, but its monotonic lease is still live. Wait up to
                // `min(call_deadline, lease_expires_at)` before deciding.
                wait_until_deadline_or_stop(call_deadline.min(lease_expires_at), &self.shared.stop);
                if Instant::now() >= lease_expires_at {
                    Ok(self.requeue_after_cancel_or_expiry(
                        job_id,
                        worker_id,
                        lease_term,
                        attempt,
                        epoch,
                        CancelPlacementOutcome::LeaseExpiredAndRequeued,
                    ))
                } else {
                    Ok(CancelPlacementOutcome::TimedOutLeaseLive)
                }
            }
            CancelPlan::SendCancel {
                worker_id,
                lease_term,
                attempt,
                epoch,
                lease_expires_at,
                corr,
                outbound,
                req,
                slot,
            } => {
                let send_ok = outbound
                    .enqueue(&WorkerMessage::CancelRequest(req), corr)
                    .is_ok();

                #[cfg(test)]
                let lease_expires_at =
                    if send_ok && let Some(hook) = &self.shared.cancel_wait_deadline {
                        hook(lease_expires_at)
                    } else {
                        lease_expires_at
                    };
                let wait_deadline = call_deadline.min(lease_expires_at);
                let status = if send_ok {
                    slot.wait_until(wait_deadline, &self.shared.stop)
                } else {
                    None
                };

                {
                    let mut state = self.shared.lock_state();
                    state.pending_cancels.remove(&(worker_id, lease_term, corr));
                }

                // If send failed or worker disconnected before `wait_deadline`, honor
                // `min(call_deadline, lease_expires_at)` so a lease expiring within the
                // caller's timeout still fences cleanly.
                if status.is_none() && !self.shared.is_shutdown() {
                    wait_until_deadline_or_stop(wait_deadline, &self.shared.stop);
                }

                match status {
                    Some(CancelStatus::Cancelled) => Ok(self.requeue_after_cancel_or_expiry(
                        job_id,
                        worker_id,
                        lease_term,
                        attempt,
                        epoch,
                        CancelPlacementOutcome::CancelledAndRequeued,
                    )),
                    Some(CancelStatus::Running) => Ok(CancelPlacementOutcome::AlreadyRunning),
                    Some(CancelStatus::Exited) => Ok(CancelPlacementOutcome::AlreadyExited),
                    None => {
                        if Instant::now() >= lease_expires_at {
                            Ok(self.requeue_after_cancel_or_expiry(
                                job_id,
                                worker_id,
                                lease_term,
                                attempt,
                                epoch,
                                CancelPlacementOutcome::LeaseExpiredAndRequeued,
                            ))
                        } else {
                            Ok(CancelPlacementOutcome::TimedOutLeaseLive)
                        }
                    }
                }
            }
        }
    }

    pub(in crate::scheduler) fn requeue_after_cancel_or_expiry(
        &self,
        job_id: JobId,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        attempt: Attempt,
        epoch: PlacementEpoch,
        outcome: CancelPlacementOutcome,
    ) -> CancelPlacementOutcome {
        let (requeued, summary) = {
            let mut state = self.shared.after_exit(self.shared.lock_state(), job_id);
            if state.shutdown {
                return CancelPlacementOutcome::TimedOutLeaseLive;
            }
            if outcome == CancelPlacementOutcome::LeaseExpiredAndRequeued
                && state
                    .session_lease_expires_at(worker_id, lease_term)
                    .is_some_and(|at| Instant::now() < at)
            {
                return CancelPlacementOutcome::TimedOutLeaseLive;
            }
            let release_res = {
                let Some(job) = state.jobs.get_mut(&job_id) else {
                    return CancelPlacementOutcome::NotPlaced;
                };
                let matches = job.active_placement.as_ref().is_some_and(|a| {
                    a.worker_id == worker_id
                        && a.lease_term == lease_term
                        && a.attempt == attempt
                        && a.epoch == epoch
                        && !a.committing
                });
                if !matches {
                    return CancelPlacementOutcome::NotPlaced;
                }
                let active = job.active_placement.take().expect("checked above");
                job.phase = JobPhase::Pending;
                job.retry_after = None;
                active.reserved.then_some(active.reservation_seq)
            };

            state.exclude_worker_for_job(
                job_id,
                worker_id,
                ExclusionKind::Transient,
                Instant::now(),
            );
            let summary = release_res
                .and_then(|res_seq| state.release_active_reservation(worker_id, res_seq, job_id));
            state.enqueue_pending_front(job_id);
            self.shared.placement_cv.notify_all();
            (true, summary)
        };

        if let Some(s) = summary {
            let _ = self.shared.log.register_worker(s);
        }
        if requeued {
            outcome
        } else {
            CancelPlacementOutcome::NotPlaced
        }
    }

    /// Cordon a worker locally, send [`WorkerMessage::DrainRequest`], and wait for
    /// [`DrainResponse`] up to `timeout`.
    pub fn drain_worker(
        &self,
        worker_id: WorkerId,
        deadline_ms: u64,
        timeout: Duration,
    ) -> Result<Option<DrainResponse>, String> {
        let corr = self.shared.next_correlation_id();
        let (outbound, lease_term, summary, slot) = {
            let mut state = self.shared.lock_state();
            let (outbound, lease_term) = {
                let Some(worker) = state.workers.get_mut(&worker_id) else {
                    return Ok(None);
                };
                worker.draining = true;
                (Arc::clone(&worker.outbound), worker.lease_term)
            };
            state.worker_table.set_draining(worker_id, true);
            let summary = state
                .worker_summary(worker_id)
                .expect("worker exists above");
            let slot = ReplySlot::new();
            state
                .pending_drains
                .insert((worker_id, lease_term, corr), Arc::clone(&slot));
            (outbound, lease_term, summary, slot)
        };

        let _ = self.shared.log.register_worker(summary);
        let send_res = outbound.enqueue(
            &WorkerMessage::DrainRequest(DrainRequest {
                lease_term,
                deadline_ms,
            }),
            corr,
        );
        let resp = if send_res.is_ok() {
            slot.wait_until(Instant::now() + timeout, &self.shared.stop)
        } else {
            None
        };
        {
            let mut state = self.shared.lock_state();
            state.pending_drains.remove(&(worker_id, lease_term, corr));
        }
        Ok(resp)
    }

    /// Forward a [`TerminateRequest`] for `job_id` to its currently hosting worker.
    ///
    /// Supports workers that rejoined with a newer `LeaseTerm` (re-attached live wardens)
    /// by addressing the worker with its current `LeaseTerm`.
    pub fn terminate_job(
        &self,
        job_id: JobId,
        grace_ms: u32,
        timeout: Duration,
    ) -> Result<Option<TerminateResponse>, String> {
        let corr = self.shared.next_correlation_id();
        let (worker_id, worker_lease_term, outbound, req, slot) = {
            let mut state = self.shared.after_exit(self.shared.lock_state(), job_id);
            if state.shutdown {
                return Ok(None);
            }
            let leader_term = state.leader_term;
            let Some(active) = state
                .jobs
                .get(&job_id)
                .and_then(|j| j.active_placement.clone())
            else {
                return Ok(None);
            };
            let Some(worker) = state
                .workers
                .get(&active.worker_id)
                .filter(|w| w.lease_term >= active.lease_term)
            else {
                return Ok(None);
            };
            let outbound = Arc::clone(&worker.outbound);
            let current_lease_term = worker.lease_term;
            let slot = ReplySlot::new();
            state.pending_terminates.insert(
                (active.worker_id, current_lease_term, corr),
                Arc::clone(&slot),
            );
            (
                active.worker_id,
                current_lease_term,
                outbound,
                TerminateRequest {
                    leader_term,
                    lease_term: current_lease_term,
                    job_id,
                    epoch: active.epoch,
                    grace_ms,
                },
                slot,
            )
        };

        let send_res = outbound.enqueue(&WorkerMessage::TerminateRequest(req), corr);
        let resp = if send_res.is_ok() {
            slot.wait_until(Instant::now() + timeout, &self.shared.stop)
        } else {
            None
        };
        {
            let mut state = self.shared.lock_state();
            state
                .pending_terminates
                .remove(&(worker_id, worker_lease_term, corr));
        }
        Ok(resp)
    }
}
