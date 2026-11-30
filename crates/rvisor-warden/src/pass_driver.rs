//! Background [`PassScheduler`] driver for `rvisor-warden` (Step 8 / S9).
//!
//! Runs periodic timer and dirty-threshold incremental snapshot passes on a
//! dedicated stoppable background thread (`warden-pass-driver`) without
//! busy-spinning, honoring active `/run/rvisor/hold` registrations and tearing
//! down cleanly on sandbox exit or drop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_kernel_core::host;
use rvisor_protocol::{HostArch, JobId};
use rvisor_warden_guestfs::{GuestFs, MaintenanceKind};
use rvisor_warden_snapshot::{
    CaptureOptions, PassMetrics, PassPolicy, PassScheduler, SnapshotError, SnapshotMode,
};

use crate::error::WardenError;
use crate::runtime::LiveSnapshotter;

const NANOS_PER_MS: u64 = 1_000_000;
const MIN_WAIT: Duration = Duration::from_millis(1);
const MAX_IDLE_WAIT: Duration = Duration::from_millis(50);
const HOLD_RECHECK_WAIT: Duration = Duration::from_millis(15);
const ERROR_BACKOFF_WAIT: Duration = Duration::from_millis(20);

#[derive(Default)]
struct PassDriverShared {
    stop: bool,
    pending_dirty_bytes: u64,
    pass_count: u64,
    last_manifest_id: Option<BlobId>,
    history: Vec<PassMetrics>,
    deferred_by_hold_count: u64,
    last_error: Option<String>,
}

struct PassDriverSync {
    state: Mutex<PassDriverShared>,
    cv: Condvar,
}

impl PassDriverSync {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PassDriverShared::default()),
            cv: Condvar::new(),
        })
    }
}

/// Cloneable read/control observer for a sandbox's background [`PassScheduler`] driver.
#[derive(Clone)]
pub struct BackgroundPassObserver {
    sync: Arc<PassDriverSync>,
}

impl BackgroundPassObserver {
    /// Number of durable passes committed so far.
    pub fn pass_count(&self) -> u64 {
        self.sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pass_count
    }

    /// Manifest [`BlobId`] of the most recently committed background pass, if any.
    pub fn last_manifest_id(&self) -> Option<BlobId> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_manifest_id
    }

    /// Snapshot of all [`PassMetrics`] recorded so far.
    pub fn history(&self) -> Vec<PassMetrics> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .history
            .clone()
    }

    /// Number of scheduled pass attempts deferred because a guest held `/run/rvisor/hold`.
    pub fn deferred_by_hold_count(&self) -> u64 {
        self.sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deferred_by_hold_count
    }

    /// Last non-fatal snapshot error observed by the background driver, if any.
    pub fn last_error(&self) -> Option<String> {
        self.sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_error
            .clone()
    }

    /// Feed newly dirtied bytes into the background [`PassScheduler`] and wake it immediately.
    pub fn record_dirty_bytes(&self, bytes: u64) {
        let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending_dirty_bytes = guard.pending_dirty_bytes.saturating_add(bytes);
        self.sync.cv.notify_all();
    }

    /// Request the background pass driver to stop (non-blocking).
    pub fn request_stop(&self) {
        let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.stop = true;
        self.sync.cv.notify_all();
    }

    /// Block up to `timeout` until at least `target_passes` have committed, returning `true`
    /// if reached before timeout.
    pub fn wait_for_passes(&self, target_passes: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.pass_count >= target_passes {
                return true;
            }
            if guard.stop {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .sync
                .cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// Block up to `timeout` until at least `target_deferrals` hold deferrals have been observed.
    pub fn wait_for_hold_deferrals(&self, target_deferrals: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.deferred_by_hold_count >= target_deferrals {
                return true;
            }
            if guard.stop {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .sync
                .cv
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }
}

/// Owned lifecycle handle for the background [`PassScheduler`] thread stored in
/// [`crate::runtime::RunningSandbox`].
pub(crate) struct BackgroundPassHandle {
    sync: Arc<PassDriverSync>,
    worker: Option<JoinHandle<()>>,
}

impl BackgroundPassHandle {
    /// Spawn the stoppable `warden-pass-driver` background thread.
    pub(crate) fn spawn(
        snapshotter: LiveSnapshotter,
        guestfs: Weak<GuestFs>,
        store: Arc<dyn BlobStore>,
        policy: PassPolicy,
        arch: HostArch,
        job_id: JobId,
        exited: Arc<AtomicBool>,
    ) -> Result<(Self, BackgroundPassObserver), WardenError> {
        let sync = PassDriverSync::new();
        let worker_sync = Arc::clone(&sync);
        let worker = thread::Builder::new()
            .name("warden-pass-driver".into())
            .spawn(move || {
                run_pass_driver(
                    worker_sync,
                    snapshotter,
                    guestfs,
                    store,
                    policy,
                    arch,
                    job_id,
                    exited,
                );
            })
            .map_err(WardenError::ThreadSpawn)?;
        let observer = BackgroundPassObserver {
            sync: Arc::clone(&sync),
        };
        Ok((
            Self {
                sync,
                worker: Some(worker),
            },
            observer,
        ))
    }

    /// Signal the background thread to stop without blocking.
    pub(crate) fn signal_stop(&self) {
        let mut guard = self.sync.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.stop = true;
        self.sync.cv.notify_all();
    }

    /// Signal stop and join the background thread.
    pub(crate) fn stop_and_join(&mut self) {
        self.signal_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for BackgroundPassHandle {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

const ALL_MAINTENANCE_KINDS: [MaintenanceKind; 4] = [
    MaintenanceKind::Pause,
    MaintenanceKind::Migrate,
    MaintenanceKind::Terminate,
    MaintenanceKind::Renumber,
];

/// Return `Some(remaining_ns)` if any active `/run/rvisor/hold` registration has not yet
/// expired at `now_ns`.
fn active_unexpired_hold_remaining_ns(guestfs: &GuestFs, now_ns: u64) -> Option<u64> {
    if guestfs.active_hold_count() == 0 {
        return None;
    }
    let mut max_remaining: Option<u64> = None;
    for kind in ALL_MAINTENANCE_KINDS {
        if let Some(deadline_ns) = guestfs.max_hold_deadline_ns(kind)
            && deadline_ns > now_ns
        {
            let rem = deadline_ns - now_ns;
            max_remaining = Some(max_remaining.map_or(rem, |cur| cur.max(rem)));
        }
    }
    max_remaining
}

fn next_wait_duration(scheduler: &PassScheduler, now_ns: u64) -> Duration {
    let policy = scheduler.tracker().policy();
    if policy.is_exempt_from_exposure() || policy.max_exposure_ms == 0 {
        return MAX_IDLE_WAIT;
    }
    let elapsed_ns = now_ns.saturating_sub(scheduler.tracker().last_committed_pass_ns());
    let target_ns = policy.max_exposure_ms.saturating_mul(NANOS_PER_MS);
    if elapsed_ns >= target_ns {
        MIN_WAIT
    } else {
        Duration::from_nanos(target_ns - elapsed_ns).clamp(MIN_WAIT, MAX_IDLE_WAIT)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pass_driver(
    sync: Arc<PassDriverSync>,
    snapshotter: LiveSnapshotter,
    guestfs: Weak<GuestFs>,
    store: Arc<dyn BlobStore>,
    policy: PassPolicy,
    arch: HostArch,
    job_id: JobId,
    exited: Arc<AtomicBool>,
) {
    let mut scheduler = PassScheduler::start_now(policy);

    loop {
        {
            let mut guard = sync.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stop || exited.load(Ordering::Acquire) {
                break;
            }
            let dirty = std::mem::take(&mut guard.pending_dirty_bytes);
            if dirty > 0 {
                scheduler.record_dirty_bytes(dirty);
            }
        }

        let now_ns = host().monotonic_nanos();
        let trigger = scheduler.should_trigger(now_ns);
        if !trigger.should_run() {
            let wait = next_wait_duration(&scheduler, now_ns);
            let mut guard = sync.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.stop || exited.load(Ordering::Acquire) || guard.pending_dirty_bytes > 0 {
                continue;
            }
            let (next, _) = sync
                .cv
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
            if guard.stop || exited.load(Ordering::Acquire) {
                break;
            }
            continue;
        }

        // Honor active `/run/rvisor/hold` registrations before triggering a pass.
        if let Some(g) = guestfs.upgrade()
            && let Some(rem_ns) = active_unexpired_hold_remaining_ns(&g, now_ns)
        {
            let wait = Duration::from_nanos(rem_ns).clamp(MIN_WAIT, HOLD_RECHECK_WAIT);
            let mut guard = sync.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.deferred_by_hold_count = guard.deferred_by_hold_count.saturating_add(1);
            sync.cv.notify_all();
            if guard.stop || exited.load(Ordering::Acquire) {
                break;
            }
            let _ = sync
                .cv
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            continue;
        }

        let is_first_pass = scheduler.pass_count() == 0;
        let mut sandbox_exited = false;
        let res = scheduler.maybe_run_pass(now_ns, |sched_mode| {
            let effective_mode = if is_first_pass {
                SnapshotMode::Full
            } else {
                sched_mode
            };
            let options = match effective_mode {
                SnapshotMode::Full => CaptureOptions::durable_full(job_id, arch),
                SnapshotMode::Delta => CaptureOptions::durable_delta(job_id, arch),
            };
            snapshotter.snapshot_live(&store, options).map_err(|err| {
                if matches!(err, WardenError::SandboxExited) {
                    sandbox_exited = true;
                }
                match err {
                    WardenError::Snapshot(se) => se,
                    other => SnapshotError::InvalidArgument(other.to_string()),
                }
            })
        });

        match res {
            Ok(Some(mut metrics)) => {
                if is_first_pass {
                    metrics.mode = SnapshotMode::Full;
                }
                let mut guard = sync.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.pass_count = scheduler.pass_count();
                guard.last_manifest_id = Some(metrics.manifest_id);
                guard.history.push(metrics);
                guard.last_error = None;
                sync.cv.notify_all();
            }
            Ok(None) => {}
            Err(err) => {
                if sandbox_exited || exited.load(Ordering::Acquire) {
                    break;
                }
                let mut guard = sync.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.last_error = Some(err.to_string());
                sync.cv.notify_all();
                if guard.stop {
                    break;
                }
                let _ = sync
                    .cv
                    .wait_timeout(guard, ERROR_BACKOFF_WAIT)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}
