//! Spot-aware phased / canary rollout controller (`design-notes/spot.md`).
//!
//! Key guarantees:
//! - Spot reclaim notices, rebalance recommendations, and cloud instance terminations are
//!   explicitly classified as **non-failures** (`EventClassification::SpotChurnNonFailure`),
//!   so spot churn NEVER triggers false rollout halts or rollbacks.
//! - Real worker-build health failures or crashes DO halt and roll back the rollout.
//! - In-place upgrades NEVER start on a worker that already has an active reclaim notice,
//!   rebalance cordon, or drain in progress.
//! - Rollouts never falsely complete while the eligible in-place cohort is empty or while
//!   temporarily draining/cordoned on-demand workers remain on `previous_build` (M6).
//! - Supports upgrade-by-turnover on reclaimable pools (`spot.md`: "on reclaimable pools the
//!   cheapest worker upgrade is none"), with an opt-in urgent in-place override.

use std::collections::BTreeSet;

use rvisor_protocol::{Digest, WorkerId, format_worker_id};

use crate::cloud::CloudInstanceId;
use crate::error::AutoscalerError;

/// One stage in a phased rollout progression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RolloutPhase {
    /// Initial small canary cohort before wider percentage expansion.
    Canary {
        max_workers: u32,
        min_healthy_observations: u32,
    },
    /// Percentage of eligible workers upgraded (1..=100).
    Percentage { percent: u8 },
}

/// Configuration for [`RolloutController`].
#[derive(Clone, Debug, PartialEq)]
pub struct RolloutConfig {
    pub phases: Vec<RolloutPhase>,
    /// Maximum concurrent in-flight upgrades across the fleet.
    pub max_unavailable: u32,
    /// Maximum real build failures tolerated during canary phase (default `0`).
    pub max_canary_failures: u32,
    /// Maximum real build failure ratio tolerated during percentage phases (e.g. `0.10`).
    pub max_failure_rate: f64,
    /// Minimum number of real failures required before percentage failure-rate triggers halt.
    pub min_failures_for_rate_halt: u32,
    /// Automatically issue rollback actions when halted by real build failures.
    pub auto_rollback: bool,
    /// Prefer upgrade-by-turnover on reclaimable spot pools (`spot.md`).
    pub upgrade_reclaimable_by_turnover: bool,
    /// Urgent fix override: allow in-place upgrades on notice-free spot workers.
    pub urgent_in_place_on_spot: bool,
}

impl Default for RolloutConfig {
    fn default() -> Self {
        Self {
            phases: vec![
                RolloutPhase::Canary {
                    max_workers: 1,
                    min_healthy_observations: 1,
                },
                RolloutPhase::Percentage { percent: 25 },
                RolloutPhase::Percentage { percent: 50 },
                RolloutPhase::Percentage { percent: 100 },
            ],
            max_unavailable: 2,
            max_canary_failures: 0,
            max_failure_rate: 0.10,
            min_failures_for_rate_halt: 1,
            auto_rollback: true,
            upgrade_reclaimable_by_turnover: true,
            urgent_in_place_on_spot: false,
        }
    }
}

impl RolloutConfig {
    pub fn validate(&self) -> Result<(), AutoscalerError> {
        if self.phases.is_empty() {
            return Err(AutoscalerError::InvalidConfig(
                "rollout must define at least one phase",
            ));
        }
        if self.max_unavailable == 0 {
            return Err(AutoscalerError::InvalidConfig(
                "rollout max_unavailable must be >= 1",
            ));
        }
        if !(0.0..=1.0).contains(&self.max_failure_rate) {
            return Err(AutoscalerError::InvalidConfig(
                "rollout max_failure_rate must be in [0.0, 1.0]",
            ));
        }
        for phase in &self.phases {
            match phase {
                RolloutPhase::Canary { max_workers, .. } if *max_workers == 0 => {
                    return Err(AutoscalerError::InvalidConfig(
                        "canary phase max_workers must be >= 1",
                    ));
                }
                RolloutPhase::Percentage { percent } if *percent == 0 || *percent > 100 => {
                    return Err(AutoscalerError::InvalidConfig(
                        "percentage phase must be in 1..=100",
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Snapshot of a worker's rollout-relevant state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerRolloutState {
    pub worker_id: WorkerId,
    pub current_build: Digest,
    pub reclaimable: bool,
    pub has_reclaim_notice: bool,
    pub has_rebalance_cordon: bool,
    pub draining: bool,
    pub healthy: bool,
    pub in_flight_upgrade: bool,
}

/// Runtime or cloud event observed by [`RolloutController`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerEvent {
    /// Worker completed upgrade to `build` and passed health probes.
    UpgradeSucceeded { worker_id: WorkerId, build: Digest },
    /// Worker failed health checks on `build` -> **REAL FAILURE**.
    BuildHealthCheckFailed {
        worker_id: WorkerId,
        build: Digest,
        reason: String,
    },
    /// Worker bundle crashed on `build` -> **REAL FAILURE**.
    WorkerCrashOnNewBuild {
        worker_id: WorkerId,
        build: Digest,
        exit_code: i32,
    },
    /// Cloud spot reclaim notice arrived -> **NON-FAILURE** (never halts/rolls back rollout).
    SpotReclaimNotice {
        worker_id: WorkerId,
        deadline_unix_ms: u64,
    },
    /// Cloud confirmed/reported spot instance termination -> **NON-FAILURE**.
    CloudInstanceTerminated {
        worker_id: WorkerId,
        instance_id: CloudInstanceId,
    },
    /// Early spot rebalance recommendation -> **NON-FAILURE** (marks worker ineligible for upgrades).
    RebalanceRecommendation { worker_id: WorkerId },
}

/// Classification result returned by [`RolloutController::observe_event`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum EventClassification {
    /// Healthy upgrade progress.
    Success,
    /// Genuine failure of the target build (counts toward halt / rollback).
    RealFailure,
    /// Expected spot churn (reclaim notice, rebalance, cloud termination); excluded from failure accounting.
    SpotChurnNonFailure,
    /// Event pertained to a non-target build and does not affect this rollout.
    UnrelatedBuild,
}

/// Current lifecycle status of a rollout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RolloutStatus {
    InProgress {
        phase_index: usize,
    },
    Completed,
    Halted {
        reason: String,
    },
    RolledBack {
        reason: String,
        rollback_build: Digest,
    },
}

/// Action emitted by [`RolloutController::plan_step`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RolloutAction {
    StartInPlaceUpgrade {
        worker_id: WorkerId,
        target_build: Digest,
    },
    DeferToTurnover {
        worker_id: WorkerId,
    },
    SkipActiveNotice {
        worker_id: WorkerId,
    },
    RollbackWorker {
        worker_id: WorkerId,
        rollback_build: Digest,
    },
}

/// Summary snapshot for telemetry and assertions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RolloutSummary {
    pub status: RolloutStatus,
    pub target_build: Digest,
    pub previous_build: Digest,
    pub upgraded_workers: usize,
    pub failed_workers: usize,
    pub real_failures: u32,
    pub ignored_spot_churn_events: u32,
    pub active_notice_workers: usize,
}

/// Spot-aware phased/canary worker bundle rollout controller.
#[derive(Clone, Debug)]
pub struct RolloutController {
    config: RolloutConfig,
    previous_build: Digest,
    target_build: Digest,
    status: RolloutStatus,
    upgraded_workers: BTreeSet<WorkerId>,
    /// Workers that failed health checks or crashed on `target_build` (kept distinct from `upgraded_workers`; Minor 5).
    failed_workers: BTreeSet<WorkerId>,
    /// Deduplicated set of workers for which an upgrade was attempted (prevents failure-rate dilution; M6).
    attempted_workers: BTreeSet<WorkerId>,
    healthy_target_observations: u32,
    real_failures: u32,
    ignored_spot_churn_events: u32,
    notice_blocked_workers: BTreeSet<WorkerId>,
    terminated_workers: BTreeSet<WorkerId>,
    rollback_dispatched: BTreeSet<WorkerId>,
}

impl RolloutController {
    /// Create a new rollout controller transitioning from `previous_build` to `target_build`.
    pub fn new(
        config: RolloutConfig,
        previous_build: Digest,
        target_build: Digest,
    ) -> Result<Self, AutoscalerError> {
        config.validate()?;
        if previous_build == target_build {
            return Err(AutoscalerError::InvalidInput(
                "target_build must differ from previous_build".to_owned(),
            ));
        }
        Ok(Self {
            config,
            previous_build,
            target_build,
            status: RolloutStatus::InProgress { phase_index: 0 },
            upgraded_workers: BTreeSet::new(),
            failed_workers: BTreeSet::new(),
            attempted_workers: BTreeSet::new(),
            healthy_target_observations: 0,
            real_failures: 0,
            ignored_spot_churn_events: 0,
            notice_blocked_workers: BTreeSet::new(),
            terminated_workers: BTreeSet::new(),
            rollback_dispatched: BTreeSet::new(),
        })
    }

    pub fn status(&self) -> &RolloutStatus {
        &self.status
    }

    pub fn summary(&self) -> RolloutSummary {
        RolloutSummary {
            status: self.status.clone(),
            target_build: self.target_build,
            previous_build: self.previous_build,
            upgraded_workers: self.upgraded_workers.len(),
            failed_workers: self.failed_workers.len(),
            real_failures: self.real_failures,
            ignored_spot_churn_events: self.ignored_spot_churn_events,
            active_notice_workers: self.notice_blocked_workers.len(),
        }
    }

    /// Observe a worker or cloud event and classify whether it counts as a real failure or spot churn.
    pub fn observe_event(&mut self, event: WorkerEvent) -> EventClassification {
        match event {
            WorkerEvent::SpotReclaimNotice { worker_id, .. } => {
                // Explicitly NON-FAILURE (`spot.md`). Also block starting new upgrades on this worker.
                self.ignored_spot_churn_events = self.ignored_spot_churn_events.saturating_add(1);
                self.notice_blocked_workers.insert(worker_id);
                EventClassification::SpotChurnNonFailure
            }
            WorkerEvent::RebalanceRecommendation { worker_id } => {
                // Explicitly NON-FAILURE (`spot.md`). Do not start in-place upgrades on cordoned host.
                self.ignored_spot_churn_events = self.ignored_spot_churn_events.saturating_add(1);
                self.notice_blocked_workers.insert(worker_id);
                EventClassification::SpotChurnNonFailure
            }
            WorkerEvent::CloudInstanceTerminated { worker_id, .. } => {
                // Explicitly NON-FAILURE (`spot.md`). Remove departed host from upgraded/blocked sets.
                self.ignored_spot_churn_events = self.ignored_spot_churn_events.saturating_add(1);
                self.notice_blocked_workers.remove(&worker_id);
                self.upgraded_workers.remove(&worker_id);
                self.terminated_workers.insert(worker_id);
                EventClassification::SpotChurnNonFailure
            }
            WorkerEvent::UpgradeSucceeded { worker_id, build } => {
                if build != self.target_build {
                    return EventClassification::UnrelatedBuild;
                }
                self.failed_workers.remove(&worker_id);
                self.upgraded_workers.insert(worker_id);
                self.attempted_workers.insert(worker_id);
                self.healthy_target_observations =
                    self.healthy_target_observations.saturating_add(1);
                EventClassification::Success
            }
            WorkerEvent::BuildHealthCheckFailed {
                worker_id,
                build,
                reason,
            } => {
                if build != self.target_build {
                    return EventClassification::UnrelatedBuild;
                }
                self.upgraded_workers.remove(&worker_id);
                self.failed_workers.insert(worker_id);
                self.attempted_workers.insert(worker_id);
                self.record_real_failure(format!(
                    "worker {} health check failed on target build: {reason}",
                    format_worker_id(worker_id)
                ));
                EventClassification::RealFailure
            }
            WorkerEvent::WorkerCrashOnNewBuild {
                worker_id,
                build,
                exit_code,
            } => {
                if build != self.target_build {
                    return EventClassification::UnrelatedBuild;
                }
                self.upgraded_workers.remove(&worker_id);
                self.failed_workers.insert(worker_id);
                self.attempted_workers.insert(worker_id);
                self.record_real_failure(format!(
                    "worker {} crashed on target build with exit code {exit_code}",
                    format_worker_id(worker_id)
                ));
                EventClassification::RealFailure
            }
        }
    }

    fn record_real_failure(&mut self, reason: String) {
        self.real_failures = self.real_failures.saturating_add(1);
        let phase_idx = match self.status {
            RolloutStatus::InProgress { phase_index } => phase_index,
            _ => return,
        };
        let should_halt = match self.config.phases.get(phase_idx) {
            Some(RolloutPhase::Canary { .. }) => {
                self.real_failures > self.config.max_canary_failures
            }
            Some(RolloutPhase::Percentage { .. }) => {
                let denom = (self.attempted_workers.len() as u32)
                    .max(self.upgraded_workers.len() as u32)
                    .max(self.real_failures)
                    .max(1);
                let rate = f64::from(self.real_failures) / f64::from(denom);
                self.real_failures >= self.config.min_failures_for_rate_halt
                    && rate > self.config.max_failure_rate
            }
            None => true,
        };

        if should_halt {
            if self.config.auto_rollback {
                self.status = RolloutStatus::RolledBack {
                    reason,
                    rollback_build: self.previous_build,
                };
            } else {
                self.status = RolloutStatus::Halted { reason };
            }
        }
    }

    /// Compute the next deterministic set of [`RolloutAction`]s for the current fleet snapshot.
    pub fn plan_step(&mut self, fleet: &[WorkerRolloutState]) -> Vec<RolloutAction> {
        let mut actions = Vec::new();

        // Sync live workers on target_build into upgraded_workers (excluding failed or in-flight workers).
        let live_ids: BTreeSet<WorkerId> = fleet.iter().map(|w| w.worker_id).collect();
        self.upgraded_workers.retain(|id| live_ids.contains(id));
        for w in fleet {
            if w.current_build == self.target_build
                && w.healthy
                && !w.in_flight_upgrade
                && !self.failed_workers.contains(&w.worker_id)
            {
                self.upgraded_workers.insert(w.worker_id);
            }
        }

        match self.status {
            RolloutStatus::Completed | RolloutStatus::Halted { .. } => return actions,
            RolloutStatus::RolledBack { rollback_build, .. } => {
                let mut sorted: Vec<&WorkerRolloutState> = fleet.iter().collect();
                sorted.sort_by_key(|w| w.worker_id);
                for w in sorted {
                    let needs_rollback = w.current_build == self.target_build
                        || self.failed_workers.contains(&w.worker_id);
                    if !needs_rollback || self.rollback_dispatched.contains(&w.worker_id) {
                        continue;
                    }
                    if self.is_worker_notice_blocked(w) {
                        actions.push(RolloutAction::SkipActiveNotice {
                            worker_id: w.worker_id,
                        });
                        continue;
                    }
                    self.rollback_dispatched.insert(w.worker_id);
                    actions.push(RolloutAction::RollbackWorker {
                        worker_id: w.worker_id,
                        rollback_build,
                    });
                }
                return actions;
            }
            RolloutStatus::InProgress { .. } => {}
        }

        // Partition fleet deterministically by worker_id.
        let mut sorted: Vec<&WorkerRolloutState> = fleet.iter().collect();
        sorted.sort_by_key(|w| w.worker_id);

        let mut in_place_eligible: Vec<&WorkerRolloutState> = Vec::new();
        let mut in_flight_count = 0u32;
        let mut already_on_target_in_place = 0u32;
        let mut pending_blocked_in_place = 0u32;

        for w in &sorted {
            let defer_turnover = w.reclaimable
                && self.config.upgrade_reclaimable_by_turnover
                && !self.config.urgent_in_place_on_spot;

            // Count in-flight upgrades strictly once (never double-counted in already_on_target; M6).
            if w.in_flight_upgrade {
                if !defer_turnover {
                    in_flight_count = in_flight_count.saturating_add(1);
                }
                continue;
            }

            if w.current_build == self.target_build {
                if !defer_turnover && w.healthy && !self.failed_workers.contains(&w.worker_id) {
                    already_on_target_in_place = already_on_target_in_place.saturating_add(1);
                }
                continue;
            }

            // Worker is still on previous_build (or older).
            // Rule from `spot.md`: NEVER start an in-place upgrade on a worker with an active notice or cordon.
            if self.is_worker_notice_blocked(w) {
                actions.push(RolloutAction::SkipActiveNotice {
                    worker_id: w.worker_id,
                });
                if !defer_turnover {
                    pending_blocked_in_place = pending_blocked_in_place.saturating_add(1);
                }
                continue;
            }

            // Reclaimable spot workers upgrade by turnover unless urgent in-place override is set.
            if defer_turnover {
                actions.push(RolloutAction::DeferToTurnover {
                    worker_id: w.worker_id,
                });
                continue;
            }

            if w.healthy {
                in_place_eligible.push(w);
            } else {
                pending_blocked_in_place = pending_blocked_in_place.saturating_add(1);
            }
        }

        let total_in_place_cohort = already_on_target_in_place
            .saturating_add(in_place_eligible.len() as u32)
            .saturating_add(in_flight_count);

        // Advance phases only when the eligible in-place cohort is non-empty.
        // Never declare `Completed` when `total_in_place_cohort == 0` OR while temporarily
        // draining/cordoned/unhealthy on-demand workers remain on `previous_build` (M6).
        if total_in_place_cohort > 0 {
            while let RolloutStatus::InProgress { phase_index } = self.status {
                let Some(phase) = self.config.phases.get(phase_index) else {
                    break;
                };
                let phase_target = phase_target_count(phase, total_in_place_cohort);
                let canary_obs_ok = match phase {
                    RolloutPhase::Canary {
                        min_healthy_observations,
                        ..
                    } => self.healthy_target_observations >= *min_healthy_observations,
                    RolloutPhase::Percentage { .. } => true,
                };

                if already_on_target_in_place >= phase_target
                    && in_flight_count == 0
                    && canary_obs_ok
                {
                    if phase_index + 1 >= self.config.phases.len() {
                        if pending_blocked_in_place == 0 {
                            self.status = RolloutStatus::Completed;
                        }
                        break;
                    }
                    self.status = RolloutStatus::InProgress {
                        phase_index: phase_index + 1,
                    };
                } else {
                    break;
                }
            }
        }

        let phase_idx = match self.status {
            RolloutStatus::InProgress { phase_index } => phase_index,
            _ => return actions,
        };
        let Some(phase) = self.config.phases.get(phase_idx) else {
            return actions;
        };

        let phase_target = phase_target_count(phase, total_in_place_cohort);
        let covered = already_on_target_in_place.saturating_add(in_flight_count);
        let remaining_for_phase = phase_target.saturating_sub(covered);
        let concurrency_room = self.config.max_unavailable.saturating_sub(in_flight_count);
        let to_start = remaining_for_phase.min(concurrency_room) as usize;

        for w in in_place_eligible.into_iter().take(to_start) {
            self.attempted_workers.insert(w.worker_id);
            actions.push(RolloutAction::StartInPlaceUpgrade {
                worker_id: w.worker_id,
                target_build: self.target_build,
            });
        }

        actions
    }

    fn is_worker_notice_blocked(&self, w: &WorkerRolloutState) -> bool {
        w.has_reclaim_notice
            || w.has_rebalance_cordon
            || w.draining
            || self.notice_blocked_workers.contains(&w.worker_id)
    }
}

fn phase_target_count(phase: &RolloutPhase, cohort_size: u32) -> u32 {
    if cohort_size == 0 {
        return 0;
    }
    match phase {
        RolloutPhase::Canary { max_workers, .. } => (*max_workers).min(cohort_size),
        RolloutPhase::Percentage { percent } => {
            let raw = (u64::from(cohort_size) * u64::from(*percent)).div_ceil(100);
            (raw as u32).clamp(1, cohort_size)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spot_churn_events_never_count_as_failures() {
        let mut ctrl = RolloutController::new(RolloutConfig::default(), [1u8; 32], [2u8; 32])
            .expect("valid config");
        assert_eq!(
            ctrl.observe_event(WorkerEvent::SpotReclaimNotice {
                worker_id: 10,
                deadline_unix_ms: 500_000,
            }),
            EventClassification::SpotChurnNonFailure
        );
        assert_eq!(
            ctrl.observe_event(WorkerEvent::CloudInstanceTerminated {
                worker_id: 10,
                instance_id: CloudInstanceId::new("i-spot-10"),
            }),
            EventClassification::SpotChurnNonFailure
        );
        let summary = ctrl.summary();
        assert_eq!(summary.real_failures, 0);
        assert_eq!(summary.ignored_spot_churn_events, 2);
        assert!(matches!(summary.status, RolloutStatus::InProgress { .. }));
    }
}
