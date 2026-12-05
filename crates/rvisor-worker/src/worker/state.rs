//! Mutable in-memory worker state (`WorkerState`), sandbox entries, and wake queues.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, ConsoleStatus, JobId, JobLimits, LeaderTerm, LeaseTerm, PlacementEpoch, RequestId,
    WorkerId,
};

use crate::console::Console;
use crate::exposure::ExposureTracker;
use crate::journal::{
    ActiveSandboxRecord, CompletedOutcome, CompletedRequestRecord, ExitOutboxRecord, JournalData,
    TombstoneRecord,
};
use crate::supervisor::SandboxControl;
use crate::telemetry::{JobActivityTracker, WatermarkTracker, WorkerLocality};

use super::console_cache::ExitedConsoleCache;
use super::{MAX_EXITED_SANDBOXES, MAX_PENDING_LEASE_RENEWS, MAX_TERMINATE_TOMBSTONES};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum RequestOutcome {
    Starting,
    Running {
        job_id: JobId,
        epoch: PlacementEpoch,
        control_endpoint: String,
    },
    Failed {
        job_id: JobId,
        epoch: PlacementEpoch,
        code: i32,
        message: String,
        deadline_unix_ms: u64,
    },
    Exited {
        job_id: JobId,
        epoch: PlacementEpoch,
        deadline_unix_ms: u64,
    },
}

pub(super) struct ActiveSandboxEntry {
    pub(super) record: ActiveSandboxRecord,
    pub(super) control: Arc<SandboxControl>,
    /// `None` for a warden re-attached after a worker restart: its pipes died with
    /// the old worker process.
    pub(super) console: Option<Arc<Console>>,
    /// Tenant that owns this job, used for fair eviction of exited console rings.
    /// Zero for jobs re-attached after a worker restart (which have `console: None`).
    pub(super) tenant_id: u64,
    /// Whether this sandbox's current runtime/GPU configuration is eligible for
    /// checkpointing on spot reclaim (`false` for bare jobs, MIG slices, or `/dev/dxg`).
    pub(super) is_checkpointable: bool,
    /// Whether this sandbox has one or more attached GPUs (`gpu_count > 0` or adopted GPU broker).
    pub(super) has_gpu: bool,
    /// Total attached GPU device memory (MiB) reported by host inventory (`0` for CPU
    /// sandboxes or when VRAM could not be determined, e.g. adopted/stub brokers).
    pub(super) gpu_vram_mib: u64,
    /// Curated Vivid CPU generation tag active for this Vivid sandbox (`#2156`), if any.
    pub(super) vivid_cpu_tag: Option<String>,
}

pub(super) type ExitOutboxKey = (JobId, Attempt, PlacementEpoch);

pub(super) struct WorkerState {
    pub(super) worker_id: WorkerId,
    pub(super) lease_term: LeaseTerm,
    pub(super) lease_granted_at: Instant,
    pub(super) lease_duration_ms: u64,
    pub(super) fence_margin_ms: u64,
    pub(super) self_fenced: bool,
    /// Set when a live session self-fences (lease expiry or refused renewal) so the
    /// worker closes the fenced session once every sandbox has exited and rejoins on a
    /// fresh connection with a new lease term. Left `false` when the initial join
    /// itself delivered a zero fenced window so we do not spin against a misconfigured
    /// scheduler.
    pub(super) rejoin_on_fence: bool,
    pub(super) pending_lease_renews: VecDeque<(u64, Instant)>,
    pub(super) last_renew_sent_at: Option<Instant>,
    pub(super) locality: WorkerLocality,
    pub(super) total_cpu_millis: u32,
    pub(super) total_memory_mib: u32,
    pub(super) used_cpu_millis: u32,
    pub(super) used_memory_mib: u32,
    pub(super) draining: bool,
    pub(super) shutdown: bool,
    pub(super) drain_deadline: Option<Instant>,
    pub(super) reclaim_notice_received: bool,
    pub(super) reclaim_deadline: Option<Instant>,
    pub(super) rebalance_notice_received: bool,
    pub(super) highest_leader_term: LeaderTerm,
    pub(super) tombstones: HashMap<(RequestId, Attempt), u64>,
    pub(super) terminate_tombstones: HashSet<(JobId, PlacementEpoch)>,
    pub(super) terminate_tombstone_order: VecDeque<(JobId, PlacementEpoch)>,
    pub(super) sandboxes: HashMap<JobId, ActiveSandboxEntry>,
    pub(super) request_index: HashMap<(RequestId, Attempt), RequestOutcome>,
    pub(super) exited_sandboxes: HashMap<JobId, PlacementEpoch>,
    pub(super) exited_sandbox_order: VecDeque<JobId>,
    pub(super) exited_consoles: ExitedConsoleCache,
    pub(super) exit_outbox: HashMap<ExitOutboxKey, ExitOutboxRecord>,
    /// Minimum `ExitReport` correlation ID required to retire an outbox entry whose
    /// `ExitReason::Moved` was rewritten to `ExitReason::Killed` by a racing terminate,
    /// so an in-flight `ExitAck` for the earlier `Moved` report cannot drop the rewrite.
    pub(super) rewritten_exit_min_corr: HashMap<ExitOutboxKey, u64>,
    /// Incremented when an explicit flush (drain or reclaim notice) requires all
    /// pending outbox entries to be re-sent immediately regardless of backoff.
    pub(super) outbox_flush_gen: u64,
    pub(super) watermarks: WatermarkTracker,
    pub(super) job_activity: JobActivityTracker,
    pub(super) exposure: ExposureTracker,
}

impl WorkerState {
    pub(super) fn snapshot_journal(&self) -> JournalData {
        let mut tombstones: Vec<TombstoneRecord> = self
            .tombstones
            .iter()
            .map(
                |(&(request_id, attempt), &deadline_unix_ms)| TombstoneRecord {
                    request_id,
                    attempt,
                    deadline_unix_ms,
                },
            )
            .collect();
        tombstones.sort_by_key(|t| (t.request_id, t.attempt.0));

        let mut active_jobs: Vec<ActiveSandboxRecord> =
            self.sandboxes.values().map(|e| e.record.clone()).collect();
        active_jobs.sort_by_key(|s| s.job_id);

        let mut completed_requests: Vec<CompletedRequestRecord> = self
            .request_index
            .iter()
            .filter_map(|(&(request_id, attempt), outcome)| match outcome {
                RequestOutcome::Starting | RequestOutcome::Running { .. } => None,
                RequestOutcome::Exited {
                    job_id,
                    epoch,
                    deadline_unix_ms,
                } => Some(CompletedRequestRecord {
                    request_id,
                    attempt,
                    job_id: *job_id,
                    epoch: *epoch,
                    deadline_unix_ms: *deadline_unix_ms,
                    outcome: CompletedOutcome::Exited,
                    code: 0,
                    message: String::new(),
                }),
                RequestOutcome::Failed {
                    job_id,
                    epoch,
                    code,
                    message,
                    deadline_unix_ms,
                } => Some(CompletedRequestRecord {
                    request_id,
                    attempt,
                    job_id: *job_id,
                    epoch: *epoch,
                    deadline_unix_ms: *deadline_unix_ms,
                    outcome: CompletedOutcome::Failed,
                    code: *code,
                    message: message.clone(),
                }),
            })
            .collect();
        completed_requests.sort_by_key(|c| (c.request_id, c.attempt.0));

        let mut exit_outbox: Vec<ExitOutboxRecord> = self.exit_outbox.values().copied().collect();
        exit_outbox.sort_by_key(|r| (r.record.job_id, r.record.attempt.0, r.record.epoch.0));

        JournalData {
            highest_leader_term: self.highest_leader_term,
            tombstones,
            active_jobs,
            completed_requests,
            exit_outbox,
        }
    }

    pub(super) fn prune_expired_entries(&mut self, now_ms: u64) -> bool {
        let tomb_before = self.tombstones.len();
        self.tombstones.retain(|_, deadline| *deadline > now_ms);

        let req_before = self.request_index.len();
        self.request_index.retain(|_, outcome| match outcome {
            RequestOutcome::Starting | RequestOutcome::Running { .. } => true,
            RequestOutcome::Exited {
                deadline_unix_ms, ..
            }
            | RequestOutcome::Failed {
                deadline_unix_ms, ..
            } => *deadline_unix_ms > now_ms,
        });

        self.tombstones.len() != tomb_before || self.request_index.len() != req_before
    }

    pub(super) fn record_terminate_tombstone(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        let key = (job_id, epoch);
        if self.terminate_tombstones.insert(key) {
            self.terminate_tombstone_order.push_back(key);
            while self.terminate_tombstones.len() > MAX_TERMINATE_TOMBSTONES {
                if let Some(oldest) = self.terminate_tombstone_order.pop_front() {
                    self.terminate_tombstones.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    pub(super) fn record_exited_sandbox(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        match self.exited_sandboxes.entry(job_id) {
            Entry::Vacant(v) => {
                v.insert(epoch);
                self.exited_sandbox_order.push_back(job_id);
            }
            Entry::Occupied(mut o) => {
                if epoch.0 >= o.get().0 {
                    o.insert(epoch);
                }
            }
        }
        self.trim_exited_sandboxes();
    }

    pub(super) fn trim_exited_sandboxes(&mut self) {
        let mut remaining = self.exited_sandbox_order.len();
        while self.exited_sandboxes.len() > MAX_EXITED_SANDBOXES && remaining > 0 {
            remaining -= 1;
            let Some(oldest) = self.exited_sandbox_order.pop_front() else {
                break;
            };
            if self.exit_outbox.keys().any(|(jid, _, _)| *jid == oldest) {
                self.exited_sandbox_order.push_back(oldest);
            } else {
                self.exited_sandboxes.remove(&oldest);
                self.drop_exited_console(oldest);
            }
        }
    }

    /// Keep an exited job's output for as long as the job is remembered, within
    /// [`EXITED_CONSOLE_BUDGET_BYTES`] across all exited jobs with per-tenant fairness.
    pub(super) fn keep_exited_console(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        tenant_id: u64,
        console: Arc<Console>,
    ) {
        self.exited_consoles
            .insert(job_id, epoch, tenant_id, console);
    }

    pub(super) fn drop_exited_console(&mut self, job_id: JobId) {
        self.exited_consoles.remove(job_id);
    }

    /// Check the fence a `TerminateRequest` passes, without advancing any term, and find
    /// the console of `job_id` at `epoch`. Every mismatch is `NotFound`.
    pub(super) fn console_for(
        &self,
        leader_term: LeaderTerm,
        lease_term: LeaseTerm,
        job_id: JobId,
        epoch: PlacementEpoch,
    ) -> Result<Arc<Console>, ConsoleStatus> {
        if self.self_fenced
            || lease_term != self.lease_term
            || self.lease_expired(Instant::now())
            || leader_term < self.highest_leader_term
        {
            return Err(ConsoleStatus::NotFound);
        }
        if let Some(entry) = self.sandboxes.get(&job_id) {
            if entry.record.epoch != epoch {
                return Err(ConsoleStatus::NotFound);
            }
            return entry.console.clone().ok_or(ConsoleStatus::NoConsole);
        }
        if self.exited_sandboxes.get(&job_id) != Some(&epoch) {
            return Err(ConsoleStatus::NotFound);
        }
        self.exited_consoles
            .get(job_id, epoch)
            .ok_or(ConsoleStatus::NoConsole)
    }

    pub(super) fn lease_expired(&self, now: Instant) -> bool {
        // When lease_duration_ms <= fence_margin_ms, the fenced window is 0 -> expired.
        if self.lease_duration_ms <= self.fence_margin_ms {
            return true;
        }
        let fenced_window = Duration::from_millis(self.lease_duration_ms - self.fence_margin_ms);
        match self.lease_granted_at.checked_add(fenced_window) {
            Some(fenced_deadline) => now >= fenced_deadline,
            None => now.saturating_duration_since(self.lease_granted_at) >= fenced_window,
        }
    }

    pub(super) fn fenced_lease_deadline(&self) -> Option<Instant> {
        let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        if fenced_window_ms == 0 {
            return Some(self.lease_granted_at);
        }
        self.lease_granted_at
            .checked_add(Duration::from_millis(fenced_window_ms))
    }

    pub(super) fn push_pending_lease_renew(&mut self, correlation_id: u64, sent_at: Instant) {
        while self.pending_lease_renews.len() >= MAX_PENDING_LEASE_RENEWS {
            self.pending_lease_renews.pop_front();
        }
        self.pending_lease_renews
            .push_back((correlation_id, sent_at));
    }

    pub(super) fn remaining_fenced_lease_ms(&self, now: Instant) -> u64 {
        let fenced_window_ms = self.lease_duration_ms.saturating_sub(self.fence_margin_ms);
        if fenced_window_ms == 0 {
            return 0;
        }
        let fenced_window = Duration::from_millis(fenced_window_ms);
        let rem = match self.lease_granted_at.checked_add(fenced_window) {
            Some(fenced_deadline) => fenced_deadline.saturating_duration_since(now),
            None => {
                fenced_window.saturating_sub(now.saturating_duration_since(self.lease_granted_at))
            }
        };
        u64::try_from(rem.as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn can_fit(&self, limits: JobLimits) -> bool {
        let Some(next_cpu) = self.used_cpu_millis.checked_add(limits.cpu_millis) else {
            return false;
        };
        let Some(next_mem) = self.used_memory_mib.checked_add(limits.memory_mib) else {
            return false;
        };
        next_cpu <= self.total_cpu_millis && next_mem <= self.total_memory_mib
    }

    pub(super) fn reserve(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_add(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_add(limits.memory_mib);
    }

    pub(super) fn release(&mut self, limits: JobLimits) {
        self.used_cpu_millis = self.used_cpu_millis.saturating_sub(limits.cpu_millis);
        self.used_memory_mib = self.used_memory_mib.saturating_sub(limits.memory_mib);
    }
}

#[derive(Default)]
pub(super) struct TelemetryWake {
    pub(super) urgent: bool,
    pub(super) shutdown: bool,
}

#[derive(Default)]
pub(super) struct LeaseWake {
    pub(super) updated: bool,
    pub(super) shutdown: bool,
}

pub(super) struct WardenRenewJob {
    pub(super) deadline: Option<Instant>,
    pub(super) fallback_ms: u64,
    pub(super) controls: Vec<Arc<SandboxControl>>,
}

#[derive(Default)]
pub(super) struct WardenRenewQueue {
    pub(super) latest: Option<WardenRenewJob>,
    pub(super) shutdown: bool,
}
