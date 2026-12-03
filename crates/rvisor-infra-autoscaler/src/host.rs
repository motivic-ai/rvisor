//! High-level [`AutoscalerHost`] coordinating [`ScalePolicy`], [`CloudDriver`],
//! [`DrainOrchestrator`], and [`RolloutController`].

use std::collections::BTreeMap;

use rvisor_protocol::{ShapeClassId, WorkerId, format_worker_id};

use crate::cloud::{CloudDriver, CloudEvent, CloudInstance, CloudInstanceId};
use crate::drain::{
    DrainBackend, DrainOrchestrator, DrainReport, DrainTrigger, HardLossTrigger, RebalanceOutcome,
    SourceWorkerState, WorkerDrainTarget,
};
use crate::error::AutoscalerError;
use crate::policy::{ScaleAction, ScaleDecision, ScalePolicy};
use crate::rollout::{RolloutController, WorkerEvent};
use crate::signals::{FleetSignals, Locality};

/// Per-shape-class history tracked across reconciliation ticks to drive pure-function
/// cooldown and hysteresis signals deterministically.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct ClassHistory {
    last_scale_up_ms: Option<u64>,
    last_scale_down_ms: Option<u64>,
    consecutive_low_util_samples: u32,
}

/// Summary of one [`AutoscalerHost::reconcile_fleet`] tick.
#[derive(Clone, Debug, PartialEq)]
pub struct ReconcileOutcome {
    pub decision: ScaleDecision,
    pub launched: Vec<CloudInstance>,
    pub terminated: Vec<CloudInstanceId>,
}

/// Outcome of handling one [`CloudEvent`] in [`AutoscalerHost::process_cloud_events`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CloudEventOutcome {
    Rebalance(RebalanceOutcome),
    ReclaimDrained(DrainReport),
    HardKillRecovered(DrainReport),
    Ignored { description: String },
}

/// Unified autoscaler host tying together fleet scaling, cloud provisioning, spot drains,
/// and spot-aware rollout event classification.
pub struct AutoscalerHost<P, D> {
    policy: P,
    driver: D,
    drain: DrainOrchestrator,
    rollout: Option<RolloutController>,
    history: BTreeMap<ShapeClassId, ClassHistory>,
    /// Optional explicit low-util threshold override; when `None`, derives from `policy.low_utilization_threshold()`.
    low_util_threshold_override: Option<f64>,
}

impl<P: ScalePolicy, D: CloudDriver> AutoscalerHost<P, D> {
    pub fn new(policy: P, driver: D) -> Self {
        Self {
            policy,
            driver,
            drain: DrainOrchestrator::default(),
            rollout: None,
            history: BTreeMap::new(),
            low_util_threshold_override: None,
        }
    }

    pub fn with_drain(mut self, drain: DrainOrchestrator) -> Self {
        self.drain = drain;
        self
    }

    pub fn with_low_util_threshold(mut self, threshold: f64) -> Self {
        self.low_util_threshold_override = Some(threshold);
        self
    }

    pub fn low_util_threshold(&self) -> f64 {
        self.low_util_threshold_override
            .unwrap_or_else(|| self.policy.low_utilization_threshold())
    }

    pub fn attach_rollout(&mut self, rollout: RolloutController) {
        self.rollout = Some(rollout);
    }

    pub fn rollout(&self) -> Option<&RolloutController> {
        self.rollout.as_ref()
    }

    pub fn rollout_mut(&mut self) -> Option<&mut RolloutController> {
        self.rollout.as_mut()
    }

    pub fn policy(&self) -> &P {
        &self.policy
    }

    pub fn driver(&self) -> &D {
        &self.driver
    }

    pub fn drain_mut(&mut self) -> &mut DrainOrchestrator {
        &mut self.drain
    }

    /// Atomically replace the active [`ScalePolicy`] while preserving fleet history and state.
    pub fn swap_policy<P2: ScalePolicy>(self, new_policy: P2) -> AutoscalerHost<P2, D> {
        AutoscalerHost {
            policy: new_policy,
            driver: self.driver,
            drain: self.drain,
            rollout: self.rollout,
            history: self.history,
            low_util_threshold_override: self.low_util_threshold_override,
        }
    }

    /// Evaluate `signals` through `self.policy` and execute resulting launch/terminate actions
    /// against `self.driver`.
    pub fn reconcile_fleet(
        &mut self,
        mut signals: FleetSignals,
        locality_hints: &BTreeMap<ShapeClassId, Locality>,
        termination_candidates: &BTreeMap<ShapeClassId, Vec<CloudInstanceId>>,
    ) -> Result<ReconcileOutcome, AutoscalerError> {
        let low_threshold = self.low_util_threshold();
        // Hydrate tracked cooldowns and consecutive low-utilization counters into signals.
        // Never increment low-utilization hysteresis while `active_workers == 0` (M7).
        for (&class_id, sig) in &mut signals.classes {
            let entry = self.history.entry(class_id).or_default();
            let is_low = sig.active_workers > 0
                && sig.queue_depth == 0
                && sig.refusal_count == 0
                && sig.refusal_rate_per_sec == 0.0
                && sig.max_utilization() < low_threshold;
            if is_low {
                entry.consecutive_low_util_samples =
                    entry.consecutive_low_util_samples.saturating_add(1);
            } else {
                entry.consecutive_low_util_samples = 0;
            }
            if sig.last_scale_up_ms.is_none() {
                sig.last_scale_up_ms = entry.last_scale_up_ms;
            }
            if sig.last_scale_down_ms.is_none() {
                sig.last_scale_down_ms = entry.last_scale_down_ms;
            }
            if sig.consecutive_low_util_samples == 0 {
                sig.consecutive_low_util_samples = entry.consecutive_low_util_samples;
            }
        }

        let decision = self.policy.scale(&signals);
        let mut launched = Vec::new();
        let mut terminated = Vec::new();

        for action in &decision.actions {
            match action {
                ScaleAction::Launch {
                    shape_class, count, ..
                } => {
                    let Some(spec) = signals.specs.get(shape_class) else {
                        continue;
                    };
                    let hint = locality_hints.get(shape_class);
                    let instances = self.driver.launch_instances(spec, *count, hint)?;
                    if !instances.is_empty() {
                        let hist = self.history.entry(*shape_class).or_default();
                        hist.last_scale_up_ms = Some(signals.timestamp_ms);
                        hist.consecutive_low_util_samples = 0;
                        launched.extend(instances);
                    }
                }
                ScaleAction::Terminate {
                    shape_class, count, ..
                } => {
                    let mut ids: Vec<CloudInstanceId> = termination_candidates
                        .get(shape_class)
                        .cloned()
                        .unwrap_or_else(|| {
                            self.driver
                                .list_instances()
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|i| i.shape_class == *shape_class)
                                .map(|i| i.instance_id)
                                .collect()
                        });
                    ids.truncate(*count as usize);
                    if !ids.is_empty() {
                        let done = self.driver.terminate_instances(&ids)?;
                        if !done.is_empty() {
                            let hist = self.history.entry(*shape_class).or_default();
                            hist.last_scale_down_ms = Some(signals.timestamp_ms);
                            hist.consecutive_low_util_samples = 0;
                            terminated.extend(done);
                        }
                    }
                }
            }
        }

        Ok(ReconcileOutcome {
            decision,
            launched,
            terminated,
        })
    }

    /// Poll `self.driver.poll_events()` and dispatch rebalance cordons, reclaim drains,
    /// cloud-confirmed hard-kill recoveries, and rollout controller non-failure notifications.
    ///
    /// Maintains a single mutable working target table across the entire batch and pre-marks
    /// every noticed/cordoned/terminated worker before running any drains so concurrent multi-worker
    /// reclaims never overcommit destination capacity or place onto a peer being reclaimed (M2).
    pub fn process_cloud_events<B: DrainBackend>(
        &mut self,
        now_unix_ms: u64,
        sources: &BTreeMap<WorkerId, SourceWorkerState>,
        targets: &[WorkerDrainTarget],
        backend: &mut B,
    ) -> Result<Vec<CloudEventOutcome>, AutoscalerError> {
        let events = self.driver.poll_events()?;
        let mut working_targets = targets.to_vec();

        // Pre-mark all affected workers in this batch before placing any moves (M2).
        for event in &events {
            match event {
                CloudEvent::RebalanceRecommendation(rec) => {
                    if let Some(wid) = resolve_worker_id(rec.worker_id, &rec.instance_id, sources) {
                        for t in &mut working_targets {
                            if t.worker_id == wid {
                                t.rebalance_cordoned = true;
                            }
                        }
                    }
                }
                CloudEvent::ReclaimNotice(notice) => {
                    if let Some(wid) =
                        resolve_worker_id(notice.worker_id, &notice.instance_id, sources)
                    {
                        for t in &mut working_targets {
                            if t.worker_id == wid {
                                t.draining = true;
                            }
                        }
                    }
                }
                CloudEvent::InstanceTerminated {
                    instance_id,
                    worker_id,
                    ..
                } => {
                    if let Some(wid) = resolve_worker_id(*worker_id, instance_id, sources) {
                        for t in &mut working_targets {
                            if t.worker_id == wid {
                                t.draining = true;
                            }
                        }
                    }
                }
                CloudEvent::InstanceStateChanged { .. } => {}
            }
        }

        let mut outcomes = Vec::with_capacity(events.len());

        for event in events {
            match event {
                CloudEvent::RebalanceRecommendation(rec) => {
                    let Some(worker_id) =
                        resolve_worker_id(rec.worker_id, &rec.instance_id, sources)
                    else {
                        outcomes.push(CloudEventOutcome::Ignored {
                            description: format!(
                                "rebalance for untracked instance {}",
                                rec.instance_id.as_str()
                            ),
                        });
                        continue;
                    };
                    if let Some(ref mut rollout) = self.rollout {
                        rollout.observe_event(WorkerEvent::RebalanceRecommendation { worker_id });
                    }
                    let Some(source) = sources.get(&worker_id) else {
                        outcomes.push(CloudEventOutcome::Ignored {
                            description: format!(
                                "rebalance for worker {} ({}) absent from sources",
                                format_worker_id(worker_id),
                                rec.instance_id.as_str()
                            ),
                        });
                        continue;
                    };
                    let res = self.drain.handle_rebalance(source, backend)?;
                    outcomes.push(CloudEventOutcome::Rebalance(res));
                }
                CloudEvent::ReclaimNotice(notice) => {
                    let Some(worker_id) =
                        resolve_worker_id(notice.worker_id, &notice.instance_id, sources)
                    else {
                        outcomes.push(CloudEventOutcome::Ignored {
                            description: format!(
                                "reclaim notice for untracked instance {}",
                                notice.instance_id.as_str()
                            ),
                        });
                        continue;
                    };
                    if let Some(ref mut rollout) = self.rollout {
                        rollout.observe_event(WorkerEvent::SpotReclaimNotice {
                            worker_id,
                            deadline_unix_ms: notice.deadline_unix_ms,
                        });
                    }
                    let Some(source) = sources.get(&worker_id) else {
                        outcomes.push(CloudEventOutcome::Ignored {
                            description: format!(
                                "reclaim notice for worker {} ({}) absent from sources",
                                format_worker_id(worker_id),
                                notice.instance_id.as_str()
                            ),
                        });
                        continue;
                    };
                    let report = self.drain.drain_with_notice_mut(
                        source,
                        &mut working_targets,
                        DrainTrigger::SpotReclaimNotice {
                            deadline_unix_ms: notice.deadline_unix_ms,
                            source: notice.source,
                        },
                        now_unix_ms,
                        backend,
                    )?;
                    outcomes.push(CloudEventOutcome::ReclaimDrained(report));
                }
                CloudEvent::InstanceTerminated {
                    instance_id,
                    worker_id,
                    terminated_at_unix_ms,
                    ..
                } => {
                    let Some(wid) = resolve_worker_id(worker_id, &instance_id, sources) else {
                        outcomes.push(CloudEventOutcome::Ignored {
                            description: format!(
                                "termination for untracked instance {}",
                                instance_id.as_str()
                            ),
                        });
                        continue;
                    };
                    if let Some(ref mut rollout) = self.rollout {
                        rollout.observe_event(WorkerEvent::CloudInstanceTerminated {
                            worker_id: wid,
                            instance_id: instance_id.clone(),
                        });
                    }
                    let Some(source) = sources.get(&wid) else {
                        outcomes.push(CloudEventOutcome::Ignored {
                            description: format!(
                                "termination for worker {} ({}) absent from sources",
                                format_worker_id(wid),
                                instance_id.as_str()
                            ),
                        });
                        continue;
                    };
                    let report = self.drain.recover_without_notice_mut(
                        source,
                        &mut working_targets,
                        HardLossTrigger::CloudConfirmedTermination {
                            instance_id,
                            confirmed_at_unix_ms: terminated_at_unix_ms,
                        },
                        backend,
                    )?;
                    outcomes.push(CloudEventOutcome::HardKillRecovered(report));
                }
                CloudEvent::InstanceStateChanged {
                    instance_id, state, ..
                } => {
                    outcomes.push(CloudEventOutcome::Ignored {
                        description: format!(
                            "non-terminal state {:?} for instance {}",
                            state,
                            instance_id.as_str()
                        ),
                    });
                }
            }
        }

        Ok(outcomes)
    }
}

fn resolve_worker_id(
    explicit: Option<WorkerId>,
    instance_id: &CloudInstanceId,
    sources: &BTreeMap<WorkerId, SourceWorkerState>,
) -> Option<WorkerId> {
    if let Some(wid) = explicit {
        return Some(wid);
    }
    sources
        .values()
        .find(|s| s.instance_id.as_ref() == Some(instance_id))
        .map(|s| s.worker_id)
}
