//! Per-sandbox idle auto-pause policy, RAII activity tracking, and background sweeper.

mod policy;
mod tracker;

#[cfg(test)]
mod tests;

use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::routes::{ApiState, SnapshotOpError, trigger_idle_stop};

pub use policy::{
    DEFAULT_IDLE_TIMEOUT_MS, IdlePausePolicy, MAX_IDLE_TIMEOUT_MS, MIN_IDLE_TIMEOUT_MS,
};
pub use tracker::{ActivityGuard, IdleActivityTracker};

/// Default interval between background idle-pause sweep rounds.
pub const DEFAULT_IDLE_PAUSE_SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// Run one idle-pause sweep at `now_ms`, triggering `SnapshotMode::Stop` for every eligible
/// idle sandbox and returning the number of sandboxes successfully paused.
pub(crate) fn sweep_idle_pauses_once(state: &ApiState, now_ms: u64) -> usize {
    let due = state.idle_tracker.claim_due_pauses(now_ms);
    let mut paused = 0usize;
    for (job_id, tenant_id, generation) in due {
        if state.stop.load(Ordering::Acquire) {
            let finish_ms = now_ms.max(state.idle_tracker.now_ms());
            state
                .idle_tracker
                .finish_pause_attempt(job_id, generation, false, finish_ms);
            break;
        }
        match trigger_idle_stop(state, job_id, tenant_id) {
            Ok(_) => {
                let finish_ms = now_ms.max(state.idle_tracker.now_ms());
                state
                    .idle_tracker
                    .finish_pause_attempt(job_id, generation, true, finish_ms);
                state.ingress.sync_job_tunnel_members(job_id, false);
                paused += 1;
            }
            Err(SnapshotOpError::NotFound) | Err(SnapshotOpError::NotRunning("exited")) => {
                state.idle_tracker.unregister(job_id);
            }
            Err(SnapshotOpError::NotRunning("stopped")) => {
                let finish_ms = now_ms.max(state.idle_tracker.now_ms());
                state
                    .idle_tracker
                    .finish_pause_attempt(job_id, generation, true, finish_ms);
                state.ingress.sync_job_tunnel_members(job_id, false);
            }
            Err(_) => {
                let finish_ms = now_ms.max(state.idle_tracker.now_ms());
                state
                    .idle_tracker
                    .finish_pause_attempt(job_id, generation, false, finish_ms);
            }
        }
    }
    paused
}

/// Spawn the background thread that periodically invokes [`sweep_idle_pauses_once`].
pub(crate) fn spawn_idle_pause_sweeper(
    state: Arc<ApiState>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    interval: Duration,
) -> io::Result<JoinHandle<()>> {
    let interval = interval.max(Duration::from_millis(1));
    thread::Builder::new()
        .name("rvisor-api-idle-pause".to_owned())
        .spawn(move || {
            loop {
                let (lock, cv) = &*wake;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard || state.stop.load(Ordering::Acquire) {
                    break;
                }
                let (guard, _) = cv
                    .wait_timeout_while(guard, interval, |stopped| !*stopped)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard || state.stop.load(Ordering::Acquire) {
                    break;
                }
                drop(guard);

                if state.idle_pause_lease.is_leader() {
                    let now_ms = state.now_unix_ms();
                    let _ = sweep_idle_pauses_once(&state, now_ms);
                }
            }
        })
}
