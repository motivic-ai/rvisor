//! Background daemon loops: main fleet tick loop (with `RegionBlackoutScaler`,
//! `RegionBlackoutCloudGuard`, and `RolloutController` wired end-to-end) and function pool loop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_membership::RegionState;

use super::cli::AutoscalerCliConfig;
use super::drivers::BoxedFleetDriver;
use super::http_notices::SpotNoticeState;
use super::metrics::{
    DaemonMetrics, RegionBlackoutStatusSnapshot, RolloutStatusSnapshot, region_state_str,
};
use crate::fleet_cloud::{Clock, CloudDriver as FleetCloudDriver};
use crate::fleet_core::{AutoscalerCore, AutoscalerCoreConfig, FleetDemandSnapshot, LeaseToken};
use crate::function_actuator::{FunctionPoolActuator, HttpFunctionApiClient};
use crate::membership_adapter::{MembershipAutoscalerClient, worker_record_to_rollout_state};
use crate::policy::TargetBandScalePolicy;
use crate::pool_scaler::QueueSignalPoller;
use crate::region_blackout::{RegionBlackoutCloudGuard, RegionBlackoutScaler};
use crate::rollout::{RolloutController, RolloutStatus, WorkerEvent, WorkerRolloutState};
use crate::shadow::ShadowPolicyRunner;
use crate::signals::FleetSignals;
use crate::state_machine::WorkerLifecycleState;

/// Sleep granularity inside the tick loop for responsive shutdown.
const TICK_SLEEP_SLICE: Duration = Duration::from_millis(10);

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_function_loop(
    mut api_client: HttpFunctionApiClient,
    mut queue_poller: QueueSignalPoller,
    shadow: bool,
    interval: Duration,
    max_rounds: Option<u64>,
    clock: Arc<dyn Clock>,
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
) {
    let mut actuator = FunctionPoolActuator::new(shadow);
    let mut round_count: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        let now_unix_ms = clock.now_unix_ms();
        let mut fleet = FleetSignals::new(now_unix_ms);
        let _ = actuator.run_round(
            &mut api_client,
            &mut queue_poller,
            now,
            now_unix_ms,
            &mut fleet,
            || stop.load(Ordering::Acquire),
        );
        metrics.set_function_pools(actuator.status_snapshot());

        round_count = round_count.saturating_add(1);
        if let Some(limit) = max_rounds
            && round_count >= limit
        {
            break;
        }

        sleep_interruptible(interval, &stop);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_tick_loop(
    config: AutoscalerCliConfig,
    fleet_driver: BoxedFleetDriver,
    membership_client: Option<MembershipAutoscalerClient>,
    blackout_scaler: Arc<RwLock<RegionBlackoutScaler>>,
    rollout_controller: Arc<Mutex<Option<RolloutController>>>,
    clock: Arc<dyn Clock>,
    stop: Arc<AtomicBool>,
    metrics: Arc<DaemonMetrics>,
    spot_state: Arc<Mutex<SpotNoticeState>>,
) {
    let guarded_driver = RegionBlackoutCloudGuard::new(fleet_driver, Arc::clone(&blackout_scaler));
    let mut core = AutoscalerCore::new(
        guarded_driver,
        Arc::clone(&clock),
        AutoscalerCoreConfig::default(),
    );

    let mut shadow_runner = ShadowPolicyRunner::new(Box::new(TargetBandScalePolicy::default()))
        .with_candidate(
            "shadow-candidate",
            Box::new(TargetBandScalePolicy::default()),
        );

    let tick_interval = Duration::from_millis(config.tick_interval_ms);
    let reconcile_interval = Duration::from_millis(config.reconcile_interval_ms);
    let mut last_reconcile: Option<Instant> = None;
    let mut tick_count: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let now_unix_ms = clock.now_unix_ms();

        // 1. Poll membership for workers and replicated regional blackout state.
        let mut membership_tracked: Option<usize> = None;
        let mut membership_draining: Option<usize> = None;
        let mut rollout_states: Vec<WorkerRolloutState> = Vec::new();
        if let Some(ref client) = membership_client {
            if let Ok(workers) = client.list_workers() {
                let draining = workers.iter().filter(|w| w.status.is_draining()).count();
                membership_tracked = Some(workers.len());
                membership_draining = Some(draining);
                rollout_states = workers
                    .iter()
                    .map(|rec| worker_record_to_rollout_state(rec, false))
                    .collect();
            }
            if let Ok(region_records) = client.list_region_statuses()
                && !region_records.is_empty()
            {
                let mut scaler = blackout_scaler
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for rec in &region_records {
                    let _ = scaler.apply_record(rec);
                }
            }
        }

        // 2. Drain spot interruption notices ingested via the webhook into AutoscalerCore
        //    and RolloutController (so spot churn is classified as non-failure).
        {
            let mut guard = spot_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while let Some(drain) = guard.pending_drains.pop_front() {
                let _ =
                    core.on_spot_interruption_notice(&drain.instance_id, drain.deadline_unix_ms);
                let mut rollout_guard = rollout_controller
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(ref mut rollout) = *rollout_guard {
                    let _ = rollout.observe_event(WorkerEvent::SpotReclaimNotice {
                        worker_id: 0,
                        deadline_unix_ms: drain.deadline_unix_ms,
                    });
                }
            }
        }

        let lease = LeaseToken {
            owner_id: format!("autoscaler-daemon-{}", std::process::id()),
            region: config.region.clone(),
            fencing_token: 1,
            expires_at_unix_ms: now_unix_ms.saturating_add(60_000),
        };

        // 3. Periodic cloud reconciliation (always permitted even during region blackout).
        let due_for_reconcile = match last_reconcile {
            None => true,
            Some(prev) => prev.elapsed() >= reconcile_interval,
        };
        if due_for_reconcile {
            if config.shadow {
                let _ = core.driver().list_instances();
            } else {
                let _ = core.reconcile_startup(&lease);
            }
            metrics.reconcile_runs.fetch_add(1, Ordering::AcqRel);
            last_reconcile = Some(Instant::now());
        }

        // 4. Regional blackout gate + scaling evaluation (shadow dry-run vs live step).
        let (
            local_region_state,
            blackout_active,
            paused_regions,
            blackouts_entered,
            recoveries_completed,
        ) = {
            let scaler = blackout_scaler
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let state = scaler.region_state(&config.region);
            let stats = scaler.stats();
            let paused = scaler
                .all_regions()
                .values()
                .filter(|entry| entry.state == RegionState::Blackout)
                .count();
            (
                state,
                state == RegionState::Blackout,
                paused,
                stats.blackouts_entered,
                stats.recoveries_completed,
            )
        };

        let signals = FleetSignals::new(now_unix_ms);
        if config.shadow {
            let _ = shadow_runner.evaluate_tick(&signals);
            let total_divergences: u64 = shadow_runner
                .summaries()
                .iter()
                .map(|s| s.divergence_ticks)
                .sum();
            metrics
                .shadow_divergences
                .store(total_divergences, Ordering::Release);
        } else if !blackout_active {
            let demand = FleetDemandSnapshot::default();
            let _ = core.step(&lease, &demand);
        }

        // 5. Step active rollout controller against observed worker states.
        let rollout_snap = {
            let mut rollout_guard = rollout_controller
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(ref mut rollout) = *rollout_guard {
                if !rollout_states.is_empty() && !config.shadow {
                    let _ = rollout.plan_step(&rollout_states);
                }
                rollout_summary_to_snapshot(rollout)
            } else {
                RolloutStatusSnapshot::idle()
            }
        };

        // 6. Publish live observability counters.
        tick_count = tick_count.saturating_add(1);
        metrics.ticks.store(tick_count, Ordering::Release);
        metrics
            .last_tick_unix_ms
            .store(now_unix_ms, Ordering::Release);

        let core_workers = core.workers().len();
        let core_draining = core
            .workers()
            .values()
            .filter(|w| matches!(w.lifecycle, WorkerLifecycleState::Draining { .. }))
            .count();

        metrics.tracked_workers.store(
            membership_tracked.unwrap_or(core_workers),
            Ordering::Release,
        );
        metrics.active_drains.store(
            membership_draining.unwrap_or(core_draining),
            Ordering::Release,
        );
        metrics.set_region_blackout(RegionBlackoutStatusSnapshot {
            local_region_state: region_state_str(local_region_state).to_owned(),
            blackout_active,
            paused_regions,
            blackouts_entered,
            recoveries_completed,
            blocked_launches: core.driver().blocked_launches(),
        });
        metrics.set_rollout(rollout_snap);

        if let Some(limit) = config.max_ticks
            && tick_count >= limit
        {
            break;
        }

        sleep_interruptible(tick_interval, &stop);
    }
}

pub(crate) fn rollout_summary_to_snapshot(rollout: &RolloutController) -> RolloutStatusSnapshot {
    let summary = rollout.summary();
    let (active, status, current_phase_index) = match &summary.status {
        RolloutStatus::InProgress { phase_index } => (true, "in_progress", *phase_index),
        RolloutStatus::Halted { .. } => (false, "halted", 0),
        RolloutStatus::RolledBack { .. } => (false, "rolled_back", 0),
        RolloutStatus::Completed => (false, "completed", 0),
    };
    RolloutStatusSnapshot {
        active,
        status: status.to_owned(),
        current_phase_index,
        upgraded_workers: summary.upgraded_workers,
        in_flight_workers: summary.active_notice_workers,
        real_failures: summary.real_failures,
        spot_churn_events_ignored: u64::from(summary.ignored_spot_churn_events),
    }
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(TICK_SLEEP_SLICE));
    }
}
