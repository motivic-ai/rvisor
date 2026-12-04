//! Thread-safe per-sandbox activity tracking and single-flight idle-pause coordination.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use rvisor_protocol::{JobId, TenantId};

use super::policy::IdlePausePolicy;
use crate::routes::now_unix_ms;

type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Copy, Clone, Debug)]
struct IdleEntry {
    tenant_id: TenantId,
    policy: IdlePausePolicy,
    last_activity_ms: u64,
    in_flight_ops: usize,
    pause_in_flight: bool,
    paused: bool,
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
        tenant_id: TenantId,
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
            },
        );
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

    /// Record instantaneous activity on `job_id`, refreshing `last_activity_ms` and clearing `paused`.
    pub fn touch(&self, job_id: JobId, now_ms: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.last_activity_ms = now_ms;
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
                entry.last_activity_ms = now_ms;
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

    /// Atomically claim every registered sandbox eligible for idle auto-pause at `now_ms`.
    ///
    /// Each returned job has `pause_in_flight` set to `true` so concurrent sweeps cannot
    /// double-stop it. The caller MUST pair every claimed job with either
    /// [`Self::finish_pause_attempt`] or [`Self::unregister`].
    pub fn claim_due_pauses(&self, now_ms: u64) -> Vec<(JobId, TenantId)> {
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
                due.push((job_id, entry.tenant_id));
            }
        }
        due
    }

    /// Record the outcome of an idle-pause attempt previously claimed by [`Self::claim_due_pauses`].
    ///
    /// On success, marks `paused = true`. On failure/race, refreshes `last_activity_ms = now_ms`
    /// so the sandbox backs off for another `idle_timeout_ms` instead of spinning.
    pub fn finish_pause_attempt(&self, job_id: JobId, succeeded: bool, now_ms: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.pause_in_flight = false;
            if succeeded {
                entry.paused = true;
            } else {
                entry.last_activity_ms = now_ms;
            }
        }
    }

    /// Mark a paused sandbox as resumed, clearing `paused` and `pause_in_flight` and
    /// re-arming the idle countdown from `now_ms`.
    pub fn mark_resumed(&self, job_id: JobId, now_ms: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.paused = false;
            entry.pause_in_flight = false;
            entry.last_activity_ms = now_ms;
        }
    }

    fn end_activity(&self, job_id: JobId, now_ms: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&job_id) {
            entry.in_flight_ops = entry.in_flight_ops.saturating_sub(1);
            entry.last_activity_ms = now_ms;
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
