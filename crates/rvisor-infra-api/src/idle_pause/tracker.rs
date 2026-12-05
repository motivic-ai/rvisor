//! Thread-safe per-sandbox activity tracking and single-flight idle-pause coordination.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use rvisor_protocol::{JobActivitySample, JobId, ProjectId};

use super::policy::IdlePausePolicy;
use crate::routes::now_unix_ms;

type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Thread-safe callback receiving accepted worker dataplane activity samples.
pub type JobActivitySinkFn = Arc<dyn Fn(&[JobActivitySample]) + Send + Sync>;

#[derive(Copy, Clone, Debug)]
struct IdleEntry {
    tenant_id: ProjectId,
    policy: IdlePausePolicy,
    last_activity_ms: u64,
    in_flight_ops: usize,
    pause_in_flight: bool,
    paused: bool,
    generation: u64,
}

/// Thread-safe per-sandbox activity & idle-pause coordinator.
///
/// Tracks `in_flight_ops` via RAII [`ActivityGuard`]s so active `exec`, console `attach`/`logs`,
/// or tunnel holds can never race with idle `SnapshotMode::Stop`.
pub struct IdleActivityTracker {
    entries: Mutex<HashMap<JobId, IdleEntry>>,
    clock: Option<ClockFn>,
}

impl Default for IdleActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for IdleActivityTracker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.lock().map_or(0, |g| g.len());
        f.debug_struct("IdleActivityTracker")
            .field("tracked_jobs", &count)
            .field("custom_clock", &self.clock.is_some())
            .finish()
    }
}

impl IdleActivityTracker {
    /// Construct a tracker using wall-clock Unix milliseconds.
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            clock: None,
        }
    }

    /// Construct a tracker with an optional wall-clock override (Unix milliseconds).
    pub fn with_clock(clock: Option<ClockFn>) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            clock,
        }
    }

    /// Current timestamp in Unix milliseconds according to this tracker's clock.
    pub fn now_ms(&self) -> u64 {
        match &self.clock {
            Some(clock) => clock(),
            None => now_unix_ms(),
        }
    }

    /// Register a sandbox's idle pause/resume policy starting from `now_ms`.
    pub fn register(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        policy: IdlePausePolicy,
        now_ms: u64,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(
            job_id,
            IdleEntry {
                tenant_id,
                policy,
                last_activity_ms: now_ms,
                in_flight_ops: 0,
                pause_in_flight: false,
                paused: false,
                generation: 0,
            },
        );
    }

    /// Return the current monotonic lifecycle generation for `job_id`, if tracked.
    pub fn generation_of(&self, job_id: JobId) -> Option<u64> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(&job_id).map(|e| e.generation)
    }

    /// Remove a sandbox on terminal delete or exit.
    pub fn unregister(&self, job_id: JobId) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(&job_id);
    }

    /// Look up the configured [`IdlePausePolicy`] for `job_id`, if any.
    pub fn policy_for(&self, job_id: JobId) -> Option<IdlePausePolicy> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(&job_id).map(|e| e.policy)
    }

    /// Return the current monotonic `last_activity_ms` for `job_id`, if tracked.
    pub fn last_activity_ms(&self, job_id: JobId) -> Option<u64> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(&job_id).map(|e| e.last_activity_ms)
    }

    /// Record authoritative worker-reported dataplane activity (network, console I/O, exec, FS)
    /// for `job_id`, advancing `last_activity_ms` monotonically to `max(local, dataplane)`
    /// without clearing `paused` on an already-paused sandbox.
    pub fn observe_dataplane_activity(&self, job_id: JobId, last_active_ms: u64) {
        if last_active_ms == 0 {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.last_activity_ms = entry.last_activity_ms.max(last_active_ms);
        }
    }

    /// Record a batch of worker-reported dataplane activity samples under a single lock.
    pub fn observe_dataplane_activity_batch(&self, samples: &[JobActivitySample]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut updated = 0usize;
        for sample in samples {
            if sample.last_active_ms == 0 {
                continue;
            }
            if let Some(entry) = entries.get_mut(&sample.job_id)
                && sample.last_active_ms > entry.last_activity_ms
            {
                entry.last_activity_ms = sample.last_active_ms;
                updated += 1;
            }
        }
        updated
    }

    /// Build a callback suitable for `SchedulerServer::set_job_activity_sink` that feeds
    /// accepted worker telemetry directly into this tracker.
    pub fn as_activity_sink(self: &Arc<Self>) -> JobActivitySinkFn {
        let tracker = Arc::clone(self);
        Arc::new(move |samples: &[JobActivitySample]| {
            let _ = tracker.observe_dataplane_activity_batch(samples);
        })
    }

    /// Record instantaneous activity on `job_id`, refreshing `last_activity_ms` monotonically
    /// and clearing `paused`.
    pub fn touch(&self, job_id: JobId, now_ms: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.last_activity_ms = entry.last_activity_ms.max(now_ms);
            entry.paused = false;
        }
    }

    /// Begin a scoped in-flight operation (exec, console attach/read, etc.) on `job_id`.
    ///
    /// While the returned [`ActivityGuard`] is held, [`Self::claim_due_pauses`] will never
    /// select `job_id`. Dropping the guard decrements `in_flight_ops` and refreshes
    /// `last_activity_ms` so the idle countdown begins strictly after the operation completes.
    pub fn begin_activity(self: &Arc<Self>, job_id: JobId, now_ms: u64) -> ActivityGuard {
        let tracked = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = entries.get_mut(&job_id) {
                entry.in_flight_ops = entry.in_flight_ops.saturating_add(1);
                entry.last_activity_ms = entry.last_activity_ms.max(now_ms);
                true
            } else {
                false
            }
        };
        ActivityGuard {
            tracker: Arc::clone(self),
            job_id,
            tracked,
        }
    }

    /// Atomically claim every registered sandbox eligible for idle auto-pause at `now_ms`,
    /// returning `(job_id, tenant_id, generation)` for generation-fenced completion.
    ///
    /// Each returned job has `pause_in_flight` set to `true` so concurrent sweeps cannot
    /// double-stop it. The caller MUST pair every claimed job with either
    /// [`Self::finish_pause_attempt`] or [`Self::unregister`].
    pub fn claim_due_pauses(&self, now_ms: u64) -> Vec<(JobId, ProjectId, u64)> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut due = Vec::new();
        for (&job_id, entry) in entries.iter_mut() {
            if entry.policy.auto_pause
                && !entry.paused
                && !entry.pause_in_flight
                && entry.in_flight_ops == 0
                && now_ms.saturating_sub(entry.last_activity_ms) >= entry.policy.idle_timeout_ms
            {
                entry.pause_in_flight = true;
                due.push((job_id, entry.tenant_id, entry.generation));
            }
        }
        due
    }

    /// Record the outcome of an idle-pause attempt previously claimed by [`Self::claim_due_pauses`].
    ///
    /// Fenced by `expected_generation`: if [`Self::mark_resumed`] ran concurrently and bumped
    /// the generation, this stale completion is ignored so a resumed sandbox is never marked
    /// permanently paused. On failure/race, refreshes `last_activity_ms` monotonically to at
    /// least `now_ms` so the sandbox backs off instead of spinning.
    pub fn finish_pause_attempt(
        &self,
        job_id: JobId,
        expected_generation: u64,
        succeeded: bool,
        now_ms: u64,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            if entry.generation != expected_generation || !entry.pause_in_flight {
                return;
            }
            entry.pause_in_flight = false;
            if succeeded {
                entry.paused = true;
            } else {
                entry.last_activity_ms = entry.last_activity_ms.max(now_ms);
            }
        }
    }

    /// Mark a sandbox stopped after a manual `SnapshotMode::Stop` RPC, fenced by the
    /// generation captured before sending the worker stop request.
    pub fn mark_stopped_for_generation(&self, job_id: JobId, expected_generation: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            if entry.generation != expected_generation {
                return;
            }
            entry.pause_in_flight = false;
            entry.paused = true;
        }
    }

    /// Mark a paused sandbox as resumed, incrementing its lifecycle generation (invalidating
    /// any stale in-flight pause completions), clearing `paused` and `pause_in_flight`, and
    /// re-arming the idle countdown from `now_ms`.
    pub fn mark_resumed(&self, job_id: JobId, now_ms: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.generation = entry.generation.wrapping_add(1);
            entry.paused = false;
            entry.pause_in_flight = false;
            entry.last_activity_ms = entry.last_activity_ms.max(now_ms);
        }
    }

    fn end_activity(&self, job_id: JobId, now_ms: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.in_flight_ops = entry.in_flight_ops.saturating_sub(1);
            entry.last_activity_ms = entry.last_activity_ms.max(now_ms);
        }
    }
}

/// RAII guard holding one in-flight operation slot for a sandbox on [`IdleActivityTracker`].
pub struct ActivityGuard {
    tracker: Arc<IdleActivityTracker>,
    job_id: JobId,
    tracked: bool,
}

impl fmt::Debug for ActivityGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActivityGuard")
            .field("job_id", &self.job_id)
            .field("tracked", &self.tracked)
            .finish()
    }
}

impl ActivityGuard {
    /// Finish this activity guard using an explicit timestamp instead of the tracker's clock.
    pub fn finish_at(mut self, now_ms: u64) {
        if self.tracked {
            self.tracked = false;
            self.tracker.end_activity(self.job_id, now_ms);
        }
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        if self.tracked {
            self.tracked = false;
            let now_ms = self.tracker.now_ms();
            self.tracker.end_activity(self.job_id, now_ms);
        }
    }
}
