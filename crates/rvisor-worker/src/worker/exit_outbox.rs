//! Exit outbox acknowledgement handling and exponential-backoff delivery loop.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rvisor_protocol::{Attempt, ExitReport, JobId, LeaseTerm, PlacementEpoch, WorkerMessage};

use super::state::ExitOutboxKey;
use crate::journal::ExitOutboxRecord;
use crate::wire::FrameWriter;

use super::shared::WorkerShared;
use super::{EXIT_OUTBOX_MAX_RETRY_INTERVAL, EXIT_OUTBOX_RETRY_INTERVAL};

pub(super) fn handle_exit_ack(
    shared: &WorkerShared,
    job_id: JobId,
    attempt: Attempt,
    epoch: PlacementEpoch,
    correlation_id: u64,
) {
    let acked = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = (job_id, attempt, epoch);
        if let Some(&min_corr) = state.rewritten_exit_min_corr.get(&key)
            && correlation_id < min_corr
        {
            return;
        }
        if let Some(removed) = state.exit_outbox.remove(&key) {
            let prev_min_corr = state.rewritten_exit_min_corr.remove(&key);
            state.trim_exited_sandboxes();
            if let Err(err) = shared.persist_locked(&state) {
                state.exit_outbox.insert(key, removed);
                if let Some(c) = prev_min_corr {
                    state.rewritten_exit_min_corr.insert(key, c);
                }
                eprintln!("rvisor-worker: failed to persist worker journal on ExitAck: {err}");
                false
            } else {
                true
            }
        } else {
            false
        }
    };
    if acked {
        shared.outbox_ack_cv.notify_all();
    }
}

#[derive(Copy, Clone, Debug)]
struct ScheduledExit {
    last_sent: ExitOutboxRecord,
    next_send_at: Instant,
    next_retry_delay: Duration,
}

/// Per-entry send schedule for `run_exit_outbox_flusher`.
///
/// Tracks when each unacknowledged outbox entry was last transmitted and its
/// exponential backoff deadline so newly arrived exits are sent once by
/// themselves instead of re-flushing the entire outbox.
pub(super) struct ExitOutboxScheduler {
    initial_retry: Duration,
    max_retry: Duration,
    last_lease_term: Option<LeaseTerm>,
    last_flush_gen: u64,
    entries: HashMap<ExitOutboxKey, ScheduledExit>,
}

impl ExitOutboxScheduler {
    pub(super) fn new(initial_retry: Duration, max_retry: Duration) -> Self {
        Self {
            initial_retry,
            max_retry: max_retry.max(initial_retry),
            last_lease_term: None,
            last_flush_gen: 0,
            entries: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn tracked_len(&self) -> usize {
        self.entries.len()
    }

    /// Collect all outbox entries that are due at `now`, advance their per-entry
    /// backoff deadlines, prune entries no longer present in `outbox`, and
    /// return `(due_entries, earliest_next_wakeup)` in deterministic key order
    /// `(job_id, attempt, epoch)`.
    pub(super) fn poll_due(
        &mut self,
        outbox: &HashMap<ExitOutboxKey, ExitOutboxRecord>,
        lease_term: LeaseTerm,
        flush_gen: u64,
        now: Instant,
    ) -> (Vec<ExitOutboxRecord>, Option<Instant>) {
        if self.last_lease_term != Some(lease_term) || self.last_flush_gen != flush_gen {
            self.entries.clear();
            self.last_lease_term = Some(lease_term);
            self.last_flush_gen = flush_gen;
        }

        self.entries.retain(|key, _| outbox.contains_key(key));

        let mut due = Vec::new();
        let mut next_wakeup: Option<Instant> = None;

        for (&key, &record) in outbox {
            let is_new_or_rewritten = match self.entries.get(&key) {
                None => true,
                Some(scheduled) => scheduled.last_sent != record,
            };

            if is_new_or_rewritten {
                let delay = self.initial_retry;
                let next_send_at = now + delay;
                let next_retry_delay = delay.saturating_mul(2).min(self.max_retry);
                self.entries.insert(
                    key,
                    ScheduledExit {
                        last_sent: record,
                        next_send_at,
                        next_retry_delay,
                    },
                );
                due.push(record);
                next_wakeup = Some(match next_wakeup {
                    Some(cur) => cur.min(next_send_at),
                    None => next_send_at,
                });
            } else if let Some(scheduled) = self.entries.get_mut(&key) {
                if now >= scheduled.next_send_at {
                    let delay = scheduled.next_retry_delay;
                    let next_send_at = now + delay;
                    scheduled.next_send_at = next_send_at;
                    scheduled.next_retry_delay = delay.saturating_mul(2).min(self.max_retry);
                    due.push(record);
                    next_wakeup = Some(match next_wakeup {
                        Some(cur) => cur.min(next_send_at),
                        None => next_send_at,
                    });
                } else {
                    next_wakeup = Some(match next_wakeup {
                        Some(cur) => cur.min(scheduled.next_send_at),
                        None => scheduled.next_send_at,
                    });
                }
            }
        }

        due.sort_by_key(|r| (r.record.job_id, r.record.attempt.0, r.record.epoch.0));
        (due, next_wakeup)
    }
}

pub(super) fn run_exit_outbox_flusher(shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
    let mut scheduler =
        ExitOutboxScheduler::new(EXIT_OUTBOX_RETRY_INTERVAL, EXIT_OUTBOX_MAX_RETRY_INTERVAL);
    loop {
        let (lease_term, pending): (LeaseTerm, Vec<(ExitOutboxRecord, u64)>) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                let now = Instant::now();
                let (due, next_wakeup) = scheduler.poll_due(
                    &state.exit_outbox,
                    state.lease_term,
                    state.outbox_flush_gen,
                    now,
                );
                if !due.is_empty() {
                    let pending = due
                        .into_iter()
                        .map(|r| (r, shared.next_correlation_id()))
                        .collect();
                    break (state.lease_term, pending);
                }
                match next_wakeup {
                    Some(deadline) => {
                        let wait_dur = deadline.saturating_duration_since(now);
                        let (next_state, _) = shared
                            .outbox_cv
                            .wait_timeout(state, wait_dur)
                            .unwrap_or_else(|e| e.into_inner());
                        state = next_state;
                    }
                    None => {
                        state = shared
                            .outbox_cv
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                }
            }
        };

        for (entry, corr) in pending {
            if shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            let msg = WorkerMessage::ExitReport(ExitReport {
                lease_term,
                record: entry.record,
                result: entry.result,
            });
            if cp_writer.send(&msg, corr).is_err() {
                return;
            }
            crate::stage_trace::emit("exit_sent", entry.record.job_id);
        }
    }
}
