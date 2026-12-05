//! Background scheduler loops: log poller, placement loop, lease reaper, and shard discovery.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::panic::Location;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::stage_trace;
use rvisor_infra_membership::MembershipMtlsConnector;
use rvisor_protocol::{JobId, JobKind, JobTier, PlacementEpoch};

use crate::batch::{
    DEFAULT_MEMBERSHIP_SHARD_REFRESH_INTERVAL, DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT,
    batch_promote_at, discover_membership_shard_count_with_mtls,
};
use crate::wire::WorkerOutbound;

use super::config::{RefusalKind, UnsupportedJobKind, validate_create_request_for_placement};
use super::exit_pipeline::{claim_scheduler_exits, commit_exit, retry_pending_exits};
use super::shared::SchedulerShared;
#[cfg(test)]
use super::state::PlacementEvent;
use super::state::{JobPhase, TrackedJob};
use super::{EMBEDDED_POLL_WAIT_MS, REMOTE_POLL_WAIT_MS, SLOW_RENEWAL_PATH, unix_now_ms};

pub(super) fn wait_until_deadline_or_stop(deadline: Instant, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(10)),
        );
    }
}

pub(super) fn run_membership_shard_discovery(
    shared: Arc<SchedulerShared>,
    addrs: Vec<SocketAddr>,
    membership_mtls: Option<MembershipMtlsConnector>,
    mut preferred_leader: usize,
    probe_limit: u16,
) {
    while !shared.is_shutdown() {
        wait_until_deadline_or_stop(
            Instant::now() + DEFAULT_MEMBERSHIP_SHARD_REFRESH_INTERVAL,
            &shared.stop,
        );
        if shared.is_shutdown() {
            break;
        }
        if let Some(count) = discover_membership_shard_count_with_mtls(
            &addrs,
            &mut preferred_leader,
            DEFAULT_MEMBERSHIP_SHARD_RPC_TIMEOUT,
            probe_limit,
            membership_mtls.as_ref(),
        ) {
            let prev = shared.membership_shard_count.swap(count, Ordering::AcqRel);
            if prev != count {
                shared.placement_cv.notify_all();
            }
        }
    }
}

/// Closes connected worker sessions once their monotonic lease lapses so the normal
/// end-of-session path (`retire_worker_session` + `arm_departure_sweep`) retires them
/// and ends their placements promptly even when the peer leaves the TCP socket open.
pub(super) fn run_lease_reaper(shared: Arc<SchedulerShared>) {
    loop {
        let to_close: Vec<Arc<WorkerOutbound>> = {
            let mut state = shared.lock_state();
            loop {
                if state.shutdown || shared.is_shutdown() {
                    return;
                }
                let now = Instant::now();
                let mut expired = Vec::new();
                let mut earliest: Option<Instant> = None;
                for worker in state.workers.values_mut() {
                    if worker.lease_reap_signaled {
                        continue;
                    }
                    if now >= worker.lease_expires_at {
                        worker.lease_reap_signaled = true;
                        expired.push(Arc::clone(&worker.outbound));
                    } else {
                        earliest = Some(match earliest {
                            Some(cur) => cur.min(worker.lease_expires_at),
                            None => worker.lease_expires_at,
                        });
                    }
                }
                if !expired.is_empty() {
                    break expired;
                }
                match earliest {
                    None => {
                        state = shared
                            .lease_cv
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    Some(deadline) => {
                        let wait = deadline.saturating_duration_since(now);
                        let (next_state, _) = shared
                            .lease_cv
                            .wait_timeout(state, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        state = next_state;
                    }
                }
            }
        };
        for outbound in to_close {
            outbound.shutdown();
        }
    }
}

pub(super) fn run_log_poller(shared: Arc<SchedulerShared>) {
    let mut after_log_index: u64 = 0;
    // Re-read skipped creates from the log once their exits finish. A later poll may
    // already have consumed unrelated creates, or the skipped job may no longer be pending.
    let mut deferred_creates = HashMap::<JobId, u64>::new();
    let poll_wait_ms = if shared.log.is_embedded() {
        EMBEDDED_POLL_WAIT_MS
    } else {
        REMOTE_POLL_WAIT_MS
    };

    while !shared.is_shutdown() {
        let effective_wait_ms = {
            let state = shared.lock_state();
            deferred_creates.retain(|job, index| {
                if state.exits_in_flight.contains(job) {
                    true
                } else {
                    after_log_index = after_log_index.min(index.saturating_sub(1));
                    false
                }
            });
            match state.earliest_pending_exit_retry() {
                Some(at) => {
                    let now = Instant::now();
                    if now >= at {
                        0
                    } else {
                        let rem = u64::try_from(at.saturating_duration_since(now).as_millis())
                            .unwrap_or(poll_wait_ms)
                            .clamp(1, 50);
                        poll_wait_ms.min(rem)
                    }
                }
                None => poll_wait_ms,
            }
        };

        match shared
            .log
            .poll_pending_creates(after_log_index, effective_wait_ms)
        {
            Ok(batch) => {
                if batch.log_index > after_log_index {
                    after_log_index = batch.log_index;
                }
                // Resolve exact GpuClass for GPU snapshot restores outside the state lock (#1778),
                // and baked Vivid CPU tag / machine_view_digest for Vivid restores (#2156).
                let mut snapshot_gpu_classes: HashMap<
                    rvisor_protocol::Digest,
                    rvisor_protocol::GpuClass,
                > = HashMap::new();
                let mut snapshot_vivid_views: HashMap<
                    rvisor_protocol::Digest,
                    rvisor_infra_log::VividSnapshotView,
                > = HashMap::new();
                for item in &batch.items {
                    if item.request.gpu_count > 0
                        && item.request.manifest_digest != [0u8; 32]
                        && !item.request.flags.allow_gpu_cross_driver_resume()
                        && !snapshot_gpu_classes.contains_key(&item.request.manifest_digest)
                        && let Ok(Some(gc)) = shared
                            .log
                            .query_snapshot_gpu_class(item.request.manifest_digest)
                    {
                        snapshot_gpu_classes.insert(item.request.manifest_digest, gc);
                    }
                    if item.request.runtime == rvisor_protocol::JobRuntime::Vivid
                        && item.request.manifest_digest != [0u8; 32]
                        && !snapshot_vivid_views.contains_key(&item.request.manifest_digest)
                        && let Ok(Some(view)) = shared
                            .log
                            .query_snapshot_vivid_view(item.request.manifest_digest)
                    {
                        snapshot_vivid_views.insert(item.request.manifest_digest, view);
                    }
                }
                let (woke, updated_summaries) = {
                    let mut state = shared.lock_state();
                    let mut woke = false;
                    let mut summaries = Vec::new();
                    if batch.leader_term != state.leader_term {
                        state.leader_term = batch.leader_term;
                        woke = true;
                    }
                    let (now, now_unix_ms) = (Instant::now(), unix_now_ms());
                    for item in batch.items {
                        if state.exits_in_flight.contains(&item.job_id) {
                            deferred_creates
                                .entry(item.job_id)
                                .and_modify(|i| *i = (*i).min(item.log_index))
                                .or_insert(item.log_index);
                            continue;
                        }
                        let should_insert = match state.jobs.get(&item.job_id) {
                            Some(existing) => item.log_index > existing.create_log_index,
                            None => match state.refused_jobs.get(&item.job_id) {
                                Some(&(refused_idx, _)) => item.log_index > refused_idx,
                                None => true,
                            },
                        };
                        if !should_insert {
                            continue;
                        }
                        // If a newer resumed incarnation arrives before the previous
                        // incarnation's exit cleared `state.jobs`, release any reserved
                        // capacity from the overwritten placement so it never leaks.
                        if let Some(prev) = state.jobs.remove(&item.job_id) {
                            state.job_last_active_ms.remove(&item.job_id);
                            if let Some(active) = prev.active_placement
                                && active.reserved
                                && let Some(s) = state.release_active_reservation(
                                    active.worker_id,
                                    active.reservation_seq,
                                    item.job_id,
                                )
                            {
                                summaries.push(s);
                            }
                            shared.commit_cv.notify_all();
                        }
                        let next_epoch = item.next_epoch.max(PlacementEpoch(1));
                        state.prune_superseded_pending_exits(item.job_id, next_epoch);
                        // Exhaustive match on `JobKind` (no wildcard arm): future variants
                        // fail to compile until explicitly handled.
                        match item.request.kind {
                            JobKind::Sandbox | JobKind::Function | JobKind::ImageBuild => {
                                if let Err(err) =
                                    validate_create_request_for_placement(&item.request)
                                {
                                    if state.record_refused_job(
                                        item.job_id,
                                        item.log_index,
                                        RefusalKind::from_spawn_error(err),
                                    ) {
                                        shared.diagnostics.send(format!(
                                            "rvisor-infra-scheduler: refusing job {} at log_index {}: {err}",
                                            item.job_id, item.log_index
                                        ));
                                    }
                                } else {
                                    stage_trace::emit("sched_seen", item.job_id);
                                    let batch_promote_at = match item.request.flags.tier() {
                                        Ok(JobTier::Batch) => Some(batch_promote_at(
                                            item.request.batch_start_deadline_unix_ms,
                                            now_unix_ms,
                                            now,
                                        )),
                                        Ok(JobTier::OnDemand | JobTier::Spot) | Err(_) => None,
                                    };
                                    let gpu_exact_class = if item.request.gpu_count > 0
                                        && item.request.manifest_digest != [0u8; 32]
                                        && !item.request.flags.allow_gpu_cross_driver_resume()
                                    {
                                        snapshot_gpu_classes
                                            .get(&item.request.manifest_digest)
                                            .cloned()
                                    } else {
                                        None
                                    };
                                    let vivid_snapshot_view = if item.request.runtime
                                        == rvisor_protocol::JobRuntime::Vivid
                                        && item.request.manifest_digest != [0u8; 32]
                                    {
                                        snapshot_vivid_views
                                            .get(&item.request.manifest_digest)
                                            .cloned()
                                    } else {
                                        None
                                    };
                                    state.refused_jobs.remove(&item.job_id);
                                    state.jobs.insert(
                                        item.job_id,
                                        TrackedJob {
                                            create_log_index: item.log_index,
                                            request: item.request,
                                            next_attempt: 1,
                                            next_epoch,
                                            excluded_workers: HashMap::new(),
                                            all_excluded_since: None,
                                            last_committed_placement: None,
                                            phase: JobPhase::Pending,
                                            queued: false,
                                            exiting: false,
                                            retry_after: None,
                                            consecutive_failures: 0,
                                            active_placement: None,
                                            batch_promote_at,
                                            gpu_exact_class,
                                            vivid_snapshot_view,
                                        },
                                    );
                                    state.enqueue_pending_back(item.job_id);
                                    woke = true;
                                }
                            }
                            kind @ JobKind::Workflow => {
                                let err = UnsupportedJobKind::new(kind);
                                if state.record_refused_job(
                                    item.job_id,
                                    item.log_index,
                                    RefusalKind::UnsupportedJobKind(kind),
                                ) {
                                    let count = shared
                                        .unsupported_kind_refusals
                                        .fetch_add(1, Ordering::Relaxed)
                                        .saturating_add(1);
                                    shared.diagnostics.send(format!(
                                        "rvisor-infra-scheduler: refusing job {} at log_index {}: {err} (total_refusals={count})",
                                        item.job_id, item.log_index
                                    ));
                                }
                            }
                        }
                    }
                    (woke, summaries)
                };
                if !shared.is_shutdown() {
                    for summary in updated_summaries {
                        let _ = shared.log.register_worker(summary);
                    }
                }
                if woke {
                    shared.placement_cv.notify_all();
                }
            }
            Err(_) => {
                if shared.is_shutdown() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }

        if !shared.is_shutdown() {
            retry_pending_exits(&shared);
        }
    }
}

pub(super) fn run_placement_loop(shared: Arc<SchedulerShared>) {
    loop {
        let (dispatches, timed_out_exits, slow) = {
            let mut state = shared.lock_state();
            loop {
                if state.shutdown {
                    return;
                }
                let now = Instant::now();
                let membership_shards = shared.membership_shard_count.load(Ordering::Acquire);
                let (dispatches, earliest_retry, timed_out_exits) = state.prepare_dispatches(
                    &shared.plugin_host,
                    shared.placement_hook_chain.as_ref(),
                    &shared.hook_chain_evals,
                    &shared.unsupported_kind_refusals,
                    membership_shards,
                    now,
                );
                let held = now.elapsed();
                let slow = (held >= SLOW_RENEWAL_PATH)
                    .then(|| (held, dispatches.len(), state.pending_queue.len()));
                if !dispatches.is_empty() || !timed_out_exits.is_empty() {
                    let exits = timed_out_exits
                        .into_iter()
                        .map(|(rec, message)| (rec, Some(message)));
                    break (
                        dispatches,
                        claim_scheduler_exits(&shared, &mut state, exits),
                        slow,
                    );
                }
                let mut wait = if let Some(retry_at) = earliest_retry {
                    retry_at
                        .saturating_duration_since(now)
                        .clamp(Duration::from_millis(1), Duration::from_millis(200))
                } else if state.pending_queue.is_empty() {
                    Duration::from_millis(200)
                } else {
                    Duration::from_millis(50)
                };
                if let Some(at) = state.batch_backlog.next_promotion() {
                    wait = wait.min(
                        at.saturating_duration_since(now)
                            .max(Duration::from_millis(1)),
                    );
                }
                let (next, _timeout) = shared
                    .placement_cv
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|e| e.into_inner());
                state = next;
                let acquired = (Instant::now(), Location::caller());
                state.taken = acquired;
                #[cfg(test)]
                if let Some(events) = &state.placement_events {
                    let _ =
                        events.send(PlacementEvent::WaitReturned(acquired, _timeout.timed_out()));
                }
                if slow.is_some() {
                    break (dispatches, Vec::new(), slow);
                }
                if shared.billing.is_some() {
                    break (dispatches, Vec::new(), slow);
                }
            }
        };
        if let Some(slow) = slow {
            shared.report_slow_placement(slow);
        }

        if let Some(ref billing) = shared.billing
            && !shared.is_shutdown()
        {
            let due = billing.poll_due_terminations(Instant::now());
            if !due.is_empty() {
                shared.dispatch_preemption_actions(due);
            }
        }

        for (flight, rec, msg) in timed_out_exits {
            commit_exit(flight, rec, msg, false);
        }
        if !dispatches.is_empty() {
            shared.execute_dispatches(dispatches);
        }
    }
}
