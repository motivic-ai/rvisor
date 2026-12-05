//! Background worker loops: telemetry emission, lease monitor, IMDS poller, and pass scheduler.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, JobId, LeaseRenewRequest, PlacementEpoch, SnapshotMode, SnapshotParts, WorkerId,
    WorkerMessage,
};

use crate::cgroup::{CgroupSeriesFds, CgroupSeriesSample};
use crate::exposure::{SnapshotTask, is_not_checkpointable_error, warden_snapshot_timeout};
use crate::hooks::SnapshotCommitEvent;
use crate::imds::{ImdsClient, ImdsConfig, RebalanceNotice, ReclaimNotice};
use crate::pager_hook::PagerLifecycleHook;
use crate::supervisor::SandboxControl;
use crate::telemetry::remaining_ms;
use crate::wire::FrameWriter;

use super::MAX_CONCURRENT_SNAPSHOTS;
use super::shared::WorkerShared;
use super::snapshot::{invoke_snapshot_committed_hook, try_acquire_snapshot_slot_below};

pub(super) fn run_telemetry_loop(shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
    let interval = (shared.telemetry_interval_ms > 0)
        .then(|| Duration::from_millis(u64::from(shared.telemetry_interval_ms)));
    let mut due_fds: Vec<(JobId, Attempt, Arc<CgroupSeriesFds>)> = Vec::new();
    let mut samples_buf: Vec<(JobId, Attempt, CgroupSeriesSample)> = Vec::new();

    loop {
        let should_send = {
            let mut wake = shared
                .telemetry_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if wake.shutdown {
                return;
            }
            if wake.urgent {
                wake.urgent = false;
                true
            } else {
                let (mut guard, timed_out) = match interval {
                    Some(dur) => {
                        let (g, res) = shared
                            .telemetry_cv
                            .wait_timeout(wake, dur)
                            .unwrap_or_else(|e| e.into_inner());
                        (g, res.timed_out())
                    }
                    None => {
                        let g = shared
                            .telemetry_cv
                            .wait(wake)
                            .unwrap_or_else(|e| e.into_inner());
                        (g, false)
                    }
                };
                if guard.shutdown {
                    return;
                }
                if guard.urgent {
                    guard.urgent = false;
                    true
                } else {
                    timed_out
                }
            }
        };

        if !should_send || shared.shutdown.load(Ordering::Acquire) {
            continue;
        }

        let batch = shared.build_telemetry_snapshot(Instant::now());
        shared.sample_job_series_round(&mut due_fds, &mut samples_buf);
        let corr = shared.next_correlation_id();
        if cp_writer
            .send(&WorkerMessage::TelemetryBatch(batch), corr)
            .is_err()
        {
            return;
        }
    }
}

pub(super) fn run_lease_monitor(shared: Arc<WorkerShared>, cp_writer: Arc<FrameWriter>) {
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }

        enum Action {
            Wait(Duration),
            WaitIndefinite,
            CloseToRejoin,
            SendRenew(u64, LeaseRenewRequest),
            SelfFence(&'static str),
        }

        let action = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return;
            }
            if state.self_fenced {
                if state.rejoin_on_fence
                    && state.sandboxes.is_empty()
                    && shared.active_supervisors.load(Ordering::Acquire) == 0
                    && shared.self_fence_cleanup_active.load(Ordering::Acquire) == 0
                    && shared.in_flight_snapshots.load(Ordering::Acquire) == 0
                {
                    Action::CloseToRejoin
                } else {
                    Action::WaitIndefinite
                }
            } else {
                let now = Instant::now();
                let fenced_window_ms = state
                    .lease_duration_ms
                    .saturating_sub(state.fence_margin_ms);
                if fenced_window_ms == 0 {
                    // Already expired on arrival; mark fenced without emitting spurious renew.
                    state.self_fenced = true;
                    Action::WaitIndefinite
                } else if state.lease_expired(now) {
                    Action::SelfFence("monotonic lease fence expired")
                } else {
                    let fenced_window = Duration::from_millis(fenced_window_ms);
                    let renew_offset = fenced_window / 2;
                    let retry_step = (fenced_window / 4)
                        .clamp(Duration::from_millis(25), Duration::from_secs(2));
                    let fenced_deadline = state.lease_granted_at.checked_add(fenced_window);
                    let renew_at = state.lease_granted_at.checked_add(renew_offset);

                    let due_for_renew = renew_at.is_some_and(|t| now >= t)
                        && state
                            .last_renew_sent_at
                            .is_none_or(|prev| now.saturating_duration_since(prev) >= retry_step);

                    if due_for_renew {
                        let corr = shared.next_correlation_id();
                        state.push_pending_lease_renew(corr, now);
                        state.last_renew_sent_at = Some(now);
                        let req = LeaseRenewRequest {
                            worker_id: state.worker_id,
                            current_lease_term: state.lease_term,
                            draining: shared.is_draining(&state),
                            drain_until_ms: remaining_ms(state.drain_deadline, now),
                        };
                        Action::SendRenew(corr, req)
                    } else {
                        let mut next_wait = Duration::from_secs(1);
                        if let Some(dl) = fenced_deadline {
                            next_wait = next_wait.min(dl.saturating_duration_since(now));
                        }
                        if let Some(prev) = state.last_renew_sent_at {
                            let next_retry =
                                retry_step.saturating_sub(now.saturating_duration_since(prev));
                            next_wait = next_wait.min(next_retry);
                        } else if let Some(ra) = renew_at {
                            next_wait = next_wait.min(ra.saturating_duration_since(now));
                        }
                        Action::Wait(next_wait.max(Duration::from_millis(5)))
                    }
                }
            }
        };

        match action {
            Action::SelfFence(reason) => {
                shared.trigger_self_fence(reason);
            }
            Action::CloseToRejoin => {
                cp_writer.shutdown();
                return;
            }
            Action::SendRenew(corr, req) => {
                let _ = cp_writer.send(&WorkerMessage::LeaseRenewRequest(req), corr);
            }
            Action::Wait(dur) => {
                let mut wake = shared.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
                if wake.shutdown {
                    return;
                }
                if wake.updated {
                    wake.updated = false;
                    continue;
                }
                let (mut guard, _) = shared
                    .lease_cv
                    .wait_timeout(wake, dur)
                    .unwrap_or_else(|e| e.into_inner());
                if guard.shutdown {
                    return;
                }
                guard.updated = false;
            }
            Action::WaitIndefinite => {
                let mut wake = shared.lease_mu.lock().unwrap_or_else(|e| e.into_inner());
                if wake.shutdown {
                    return;
                }
                if wake.updated {
                    wake.updated = false;
                    continue;
                }
                let (mut guard, _) = shared
                    .lease_cv
                    .wait_timeout(wake, Duration::from_millis(200))
                    .unwrap_or_else(|e| e.into_inner());
                if guard.shutdown {
                    return;
                }
                guard.updated = false;
            }
        }
    }
}

pub(super) fn run_imds_poller(shared: Arc<WorkerShared>, cfg: ImdsConfig) {
    let poll_interval = cfg.poll_interval;
    let mut client = ImdsClient::new(cfg);

    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }

        if let Ok(outcome) = client.poll_once() {
            if let Some(rebalance) = outcome.rebalance {
                apply_imds_rebalance(&shared, &rebalance);
            }
            if let Some(reclaim) = outcome.reclaim {
                apply_imds_reclaim(&shared, &reclaim);
            }
        }

        let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return;
        }
        let (guard, _) = shared
            .shutdown_cv
            .wait_timeout(guard, poll_interval)
            .unwrap_or_else(|e| e.into_inner());
        if *guard {
            return;
        }
    }
}

pub(super) fn apply_imds_rebalance(shared: &WorkerShared, _notice: &RebalanceNotice) {
    let newly_triggered = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let first = !state.rebalance_notice_received;
        state.rebalance_notice_received = true;
        state.draining = true;
        state.exposure.set_rebalance_tightened(true);
        first
    };
    if newly_triggered {
        // Cordon new spawns and tighten passes without killing running sandboxes.
        shared.pool.drain_and_pause();
        shared.request_immediate_telemetry();
    }
}

pub(super) fn apply_imds_reclaim(shared: &WorkerShared, notice: &ReclaimNotice) {
    let newly_triggered = {
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let first = !state.reclaim_notice_received;
        state.reclaim_notice_received = true;
        state.draining = true;
        state.exposure.set_rebalance_tightened(true);
        if first {
            let dl = Instant::now().checked_add(Duration::from_millis(notice.deadline_ms));
            state.reclaim_deadline = dl;
            state.drain_deadline = match (state.drain_deadline, dl) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            state.outbox_flush_gen = state.outbox_flush_gen.wrapping_add(1);
        }
        first
    };
    if newly_triggered {
        shared.pool.drain_and_pause();
        let _ = shared.hooks.gpu_cleanup.on_worker_drain();
        // Flush pending exit records and push an immediate TelemetryBatch so the
        // control plane / autoscaler sees the reclaim notice without waiting for
        // the next periodic telemetry tick.
        shared.outbox_cv.notify_all();
        shared.request_immediate_telemetry();
    }
}

pub(super) fn run_pass_scheduler(shared: Arc<WorkerShared>, base_interval: Duration) {
    loop {
        let wait_dur = {
            let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return;
            }
            state.exposure.effective_pass_interval(base_interval)
        };

        {
            let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
            let (guard, _) = shared
                .shutdown_cv
                .wait_timeout(guard, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
        }

        run_pass_scheduler_once(&shared);
    }
}

pub(super) fn run_pass_scheduler_once(shared: &Arc<WorkerShared>) {
    struct PassTarget {
        worker_id: WorkerId,
        job_id: JobId,
        epoch: PlacementEpoch,
        dirty_bytes: u64,
        has_gpu: bool,
        gpu_vram_mib: u64,
        is_checkpointable: bool,
        control: Arc<SandboxControl>,
    }

    let targets: Vec<PassTarget> = {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if state.shutdown || state.self_fenced || state.lease_expired(now) {
            return;
        }
        state
            .exposure
            .jobs_needing_pass()
            .into_iter()
            .filter_map(|jid| {
                let entry = state.sandboxes.get(&jid)?;
                let dirty = state.exposure.job_exposure_bytes(jid);
                (entry.is_checkpointable && dirty > 0 && entry.control.is_alive()).then(|| {
                    PassTarget {
                        worker_id: state.worker_id,
                        job_id: jid,
                        epoch: entry.record.epoch,
                        dirty_bytes: dirty,
                        has_gpu: entry.has_gpu,
                        gpu_vram_mib: entry.gpu_vram_mib,
                        is_checkpointable: entry.is_checkpointable,
                        control: Arc::clone(&entry.control),
                    }
                })
            })
            .collect()
    };

    // Passes leave one slot free for explicit requests and run per job, so one
    // slow warden never delays the others; the scope joins them before the next round.
    thread::scope(|scope| {
        for target in targets {
            {
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if state.shutdown || state.self_fenced || state.lease_expired(now) {
                    break;
                }
            }
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            if !target.control.is_alive() {
                continue;
            }
            let Some(slot) = try_acquire_snapshot_slot_below(shared, MAX_CONCURRENT_SNAPSHOTS - 1)
            else {
                break;
            };
            let spawned = thread::Builder::new()
                .name(format!(
                    "pass-{}-{}",
                    target.job_id.shard, target.job_id.sequence
                ))
                .spawn_scoped(scope, move || {
                    let _slot = slot;
                    run_pass(
                        shared,
                        target.worker_id,
                        target.job_id,
                        target.epoch,
                        target.dirty_bytes,
                        target.has_gpu,
                        target.gpu_vram_mib,
                        target.is_checkpointable,
                        &target.control,
                    );
                });
            if spawned.is_err() {
                break;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn run_pass(
    shared: &WorkerShared,
    worker_id: WorkerId,
    job_id: JobId,
    epoch: PlacementEpoch,
    dirty_bytes: u64,
    has_gpu: bool,
    gpu_vram_mib: u64,
    is_checkpointable: bool,
    control: &SandboxControl,
) {
    if !is_checkpointable {
        return;
    }
    let parts = if has_gpu {
        SnapshotParts::FULL_GPU
    } else {
        SnapshotParts::FS_AND_MEMORY
    };
    match shared.snapshot_backend.execute_snapshot(SnapshotTask {
        worker_id,
        job_id,
        epoch,
        mode: SnapshotMode::Pass,
        parts,
        dirty_bytes,
        blob_dir: &shared.blob_dir,
        warden: control,
        timeout: warden_snapshot_timeout(has_gpu, gpu_vram_mib),
    }) {
        Ok(exec) => {
            if exec.manifest.is_zero() || exec.captured_parts.validate().is_err() {
                return;
            }
            let committed = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if !state.shutdown
                    && !state.self_fenced
                    && !state.lease_expired(now)
                    && state.sandboxes.get(&job_id).is_some_and(|entry| {
                        entry.record.epoch == epoch && entry.control.is_alive()
                    })
                {
                    state.exposure.record_snapshot_committed(
                        job_id,
                        SnapshotMode::Pass,
                        exec.uploaded_bytes,
                        exec.elapsed,
                        now,
                    );
                    true
                } else {
                    false
                }
            };
            if committed {
                let event = SnapshotCommitEvent {
                    job_id,
                    snapshot_id: shared.next_snapshot_id(),
                    epoch,
                    mode: SnapshotMode::Pass,
                    manifest_blob_id: exec.manifest,
                    captured_parts: exec.captured_parts,
                    duration_ms: u64::try_from(exec.elapsed.as_millis()).unwrap_or(u64::MAX),
                };
                invoke_snapshot_committed_hook(shared, event);
            }
        }
        Err(msg) => {
            if is_not_checkpointable_error(&msg) {
                shared.set_job_checkpointable(job_id, false);
            }
        }
    }
}

pub(super) fn run_pager_monitor(shared: Arc<WorkerShared>, pager_hook: Arc<PagerLifecycleHook>) {
    const POLL_INTERVAL: Duration = Duration::from_millis(200);
    loop {
        {
            let flag = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
            if *flag || shared.shutdown.load(Ordering::Acquire) {
                return;
            }
            let (guard, _) = shared
                .shutdown_cv
                .wait_timeout(flag, POLL_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
            if *guard || shared.shutdown.load(Ordering::Acquire) {
                return;
            }
        }
        let _ = pager_hook.check_and_resync_if_restarted();
    }
}
