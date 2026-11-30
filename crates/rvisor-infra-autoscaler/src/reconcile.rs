//! Startup cloud reconciliation, orphan/ghost repair, and worker-pushed spot interruption hub
//! (architecture issue #687, Section 3).
//!
//! Provides:
//! - [`CloudReconciler`]: reconciles [`CloudDriver::list_instances`] against C0 membership
//!   worker views on startup (or periodic audit), classifying instances as:
//!   - [`ReconcileAction::Adopted`]: running cloud instance matching a live/draining membership
//!     worker (prevents double-launch after controller restart).
//!   - [`ReconcileAction::PendingJoin`]: newly launched cloud instance not yet in membership and
//!     younger than [`ReconcileConfig::join_grace_ms`].
//!   - [`ReconcileAction::OrphanTerminated`] / [`ReconcileAction::OrphanDeferredByBlastRadius`]:
//!     cloud instance older than `join_grace_ms` with no live membership record, terminated up to
//!     [`ReconcileConfig::max_orphan_terminations_per_pass`].
//!   - [`ReconcileAction::GhostMarkedCloudTerminated`]: live/draining membership worker whose
//!     cloud instance is `Terminated` or absent from `CloudDriver::list_instances`, emitting a
//!     [`LeaseTerm`]-fenced `MarkCloudTerminated` action.
//! - [`SpotNoticeHub`]: ingests worker-pushed IMDSv2 spot interruption/rebalance notices AND
//!   EventBridge [`CloudEvent`]s, deduplicating by `(instance_id, kind, deadline_or_notice_time)`
//!   with bounded retention and producing structured [`SpotReaction`]s carrying a
//!   [`DrainTrigger`] and replacement capacity demand.

use std::collections::{BTreeMap, HashSet, VecDeque};

use rvisor_infra_membership::WorkerRecord;
use rvisor_protocol::{LeaseTerm, ShapeClassId, WorkerId};

use crate::cloud::{
    CloudDriver, CloudEvent, CloudInstance, CloudInstanceId, InstanceState, NoticeSource,
    SpotAction, parse_eventbridge_event, parse_imds_rebalance, parse_imds_spot_action,
};
use crate::drain::DrainTrigger;
use crate::error::AutoscalerError;
use crate::membership_adapter::MembershipAutoscalerClient;
use crate::signals::CapacityPool;

/// Default grace window (5 minutes) for newly launched instances to join membership before
/// being classified as orphans.
pub const DEFAULT_JOIN_GRACE_MS: u64 = 300_000;

/// Default blast-radius cap on orphan terminations per reconciliation pass.
pub const DEFAULT_MAX_ORPHAN_TERMINATIONS_PER_PASS: usize = 4;

/// Default bounded deduplication cache size for [`SpotNoticeHub`].
pub const DEFAULT_SPOT_DEDUP_CAPACITY: usize = 4_096;

/// Configuration for [`CloudReconciler`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconcileConfig {
    /// Minimum instance age (ms since `launched_at_ms`) before an unjoined cloud instance is
    /// considered an orphan eligible for termination.
    pub join_grace_ms: u64,
    /// Maximum number of orphan instances terminated in a single reconciliation pass.
    pub max_orphan_terminations_per_pass: usize,
    /// When `false`, orphans are classified as deferred rather than terminated (dry-run / safety toggle).
    pub terminate_orphans: bool,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self {
            join_grace_ms: DEFAULT_JOIN_GRACE_MS,
            max_orphan_terminations_per_pass: DEFAULT_MAX_ORPHAN_TERMINATIONS_PER_PASS,
            terminate_orphans: true,
        }
    }
}

/// Lifecycle state of a worker in C0 membership as projected for cloud reconciliation.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MembershipWorkerState {
    Active,
    Draining,
    Departed,
}

impl MembershipWorkerState {
    /// Returns `true` when the worker is still live in membership (active or draining).
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Active | Self::Draining)
    }
}

/// Minimal membership worker projection consumed by [`CloudReconciler`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipWorkerView {
    pub worker_id: WorkerId,
    pub cloud_instance_id: CloudInstanceId,
    pub lease_term: LeaseTerm,
    pub joined_at_unix_ms: u64,
    pub state: MembershipWorkerState,
}

impl MembershipWorkerView {
    /// Project a C0 [`WorkerRecord`] paired with its resolved cloud instance ID into a
    /// [`MembershipWorkerView`].
    pub fn from_worker_record(
        record: &WorkerRecord,
        cloud_instance_id: CloudInstanceId,
        joined_at_unix_ms: u64,
    ) -> Self {
        let state = if record.status.is_departed() {
            MembershipWorkerState::Departed
        } else if record.status.is_draining() {
            MembershipWorkerState::Draining
        } else {
            MembershipWorkerState::Active
        };
        Self {
            worker_id: record.worker_id,
            cloud_instance_id,
            lease_term: record.lease_term,
            joined_at_unix_ms,
            state,
        }
    }
}

/// [`LeaseTerm`]-fenced membership action to mark a vanished cloud worker terminated in C0.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarkCloudTerminatedAction {
    pub worker_id: WorkerId,
    pub cloud_instance_id: CloudInstanceId,
    pub lease_term: LeaseTerm,
}

/// Classification and action taken for a single cloud instance or membership worker during
/// reconciliation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReconcileAction {
    /// Live cloud instance matched an active or draining membership worker (adopted, no double-launch).
    Adopted {
        instance_id: CloudInstanceId,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        state: MembershipWorkerState,
    },
    /// Newly launched cloud instance not yet in membership and younger than `join_grace_ms`.
    PendingJoin {
        instance_id: CloudInstanceId,
        shape_class: ShapeClassId,
        launched_at_ms: u64,
        age_ms: u64,
    },
    /// Cloud instance older than `join_grace_ms` with no live membership record, terminated via driver.
    OrphanTerminated {
        instance_id: CloudInstanceId,
        shape_class: ShapeClassId,
        launched_at_ms: u64,
        age_ms: u64,
    },
    /// Cloud instance older than `join_grace_ms` with no live membership record, deferred by
    /// `max_orphan_terminations_per_pass` or `terminate_orphans == false`.
    OrphanDeferredByBlastRadius {
        instance_id: CloudInstanceId,
        shape_class: ShapeClassId,
        launched_at_ms: u64,
        age_ms: u64,
        reason: String,
    },
    /// Live/draining membership worker whose cloud instance is `Terminated` or absent from
    /// `CloudDriver::list_instances`; emits a `LeaseTerm`-fenced `MarkCloudTerminated` action.
    GhostMarkedCloudTerminated {
        action: MarkCloudTerminatedAction,
        reason: String,
    },
}

/// Per-instance error recorded during [`CloudReconciler::reconcile_and_apply`] without aborting
/// the remainder of the reconciliation pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconcileError {
    pub instance_id: CloudInstanceId,
    pub operation: String,
    pub message: String,
}

/// Complete report emitted by [`CloudReconciler`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReconcileReport {
    pub observed_at_unix_ms: u64,
    pub actions: Vec<ReconcileAction>,
    pub errors: Vec<ReconcileError>,
}

impl ReconcileReport {
    pub fn adopted_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, ReconcileAction::Adopted { .. }))
            .count()
    }

    pub fn pending_join_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, ReconcileAction::PendingJoin { .. }))
            .count()
    }

    pub fn orphans_terminated_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, ReconcileAction::OrphanTerminated { .. }))
            .count()
    }

    pub fn orphans_deferred_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, ReconcileAction::OrphanDeferredByBlastRadius { .. }))
            .count()
    }

    pub fn ghosts_marked_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, ReconcileAction::GhostMarkedCloudTerminated { .. }))
            .count()
    }

    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Return all [`LeaseTerm`]-fenced `MarkCloudTerminated` actions emitted for ghost workers.
    pub fn ghost_mark_actions(&self) -> Vec<MarkCloudTerminatedAction> {
        self.actions
            .iter()
            .filter_map(|a| match a {
                ReconcileAction::GhostMarkedCloudTerminated { action, .. } => Some(action.clone()),
                _ => None,
            })
            .collect()
    }

    /// Apply all emitted [`LeaseTerm`]-fenced `MarkCloudTerminated` actions to C0 membership,
    /// returning per-worker errors without aborting on individual failures (for example a stale
    /// lease term when a worker has already rejoined).
    pub fn apply_ghost_terminations(
        &self,
        membership: &MembershipAutoscalerClient,
    ) -> (Vec<WorkerId>, Vec<ReconcileError>) {
        let mut applied = Vec::new();
        let mut errors = Vec::new();
        for ghost in self.ghost_mark_actions() {
            match membership.confirm_terminated(ghost.worker_id, ghost.lease_term) {
                Ok(_) => applied.push(ghost.worker_id),
                Err(err) => errors.push(ReconcileError {
                    instance_id: ghost.cloud_instance_id,
                    operation: "mark_cloud_terminated".to_owned(),
                    message: err.to_string(),
                }),
            }
        }
        (applied, errors)
    }
}

/// Reconciles cloud provider instance inventory against C0 membership worker records.
#[derive(Clone, Debug)]
pub struct CloudReconciler {
    config: ReconcileConfig,
}

impl Default for CloudReconciler {
    fn default() -> Self {
        Self::new(ReconcileConfig::default())
    }
}

impl CloudReconciler {
    pub fn new(config: ReconcileConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &ReconcileConfig {
        &self.config
    }

    /// Pure classification pass over cloud instances and membership views without invoking any
    /// cloud mutations.
    ///
    /// Orphans that would be terminated under `self.config` are represented as
    /// [`ReconcileAction::OrphanTerminated`] in the plan; use [`Self::reconcile_and_apply`] to
    /// execute terminations against a [`CloudDriver`].
    pub fn plan(
        &self,
        cloud_instances: &[CloudInstance],
        membership_workers: &[MembershipWorkerView],
        now_unix_ms: u64,
    ) -> ReconcileReport {
        let mut actions = Vec::new();
        let (live_by_instance, cloud_by_instance) =
            build_reconcile_indexes(cloud_instances, membership_workers);

        let mut orphan_candidates: Vec<(&CloudInstance, u64)> = Vec::new();

        for (instance_id, inst) in &cloud_by_instance {
            if !is_live_cloud_state(inst.state) {
                continue;
            }
            if let Some(worker) = live_by_instance.get(instance_id) {
                actions.push(ReconcileAction::Adopted {
                    instance_id: (*instance_id).clone(),
                    worker_id: worker.worker_id,
                    lease_term: worker.lease_term,
                    state: worker.state,
                });
                continue;
            }
            let age_ms = now_unix_ms.saturating_sub(inst.launched_at_ms);
            if age_ms < self.config.join_grace_ms {
                actions.push(ReconcileAction::PendingJoin {
                    instance_id: (*instance_id).clone(),
                    shape_class: inst.shape_class,
                    launched_at_ms: inst.launched_at_ms,
                    age_ms,
                });
            } else {
                orphan_candidates.push((inst, age_ms));
            }
        }

        // Deterministic oldest-first ordering for blast-radius capping.
        orphan_candidates.sort_by(|(a, _), (b, _)| {
            a.launched_at_ms
                .cmp(&b.launched_at_ms)
                .then_with(|| a.instance_id.cmp(&b.instance_id))
        });

        let mut planned_terminations = 0usize;
        for (inst, age_ms) in orphan_candidates {
            if !self.config.terminate_orphans {
                actions.push(ReconcileAction::OrphanDeferredByBlastRadius {
                    instance_id: inst.instance_id.clone(),
                    shape_class: inst.shape_class,
                    launched_at_ms: inst.launched_at_ms,
                    age_ms,
                    reason: "terminate_orphans disabled by config".to_owned(),
                });
            } else if planned_terminations < self.config.max_orphan_terminations_per_pass {
                planned_terminations += 1;
                actions.push(ReconcileAction::OrphanTerminated {
                    instance_id: inst.instance_id.clone(),
                    shape_class: inst.shape_class,
                    launched_at_ms: inst.launched_at_ms,
                    age_ms,
                });
            } else {
                actions.push(ReconcileAction::OrphanDeferredByBlastRadius {
                    instance_id: inst.instance_id.clone(),
                    shape_class: inst.shape_class,
                    launched_at_ms: inst.launched_at_ms,
                    age_ms,
                    reason: format!(
                        "exceeded max_orphan_terminations_per_pass ({})",
                        self.config.max_orphan_terminations_per_pass
                    ),
                });
            }
        }

        collect_ghost_actions(membership_workers, &cloud_by_instance, &mut actions);

        ReconcileReport {
            observed_at_unix_ms: now_unix_ms,
            actions,
            errors: Vec::new(),
        }
    }

    /// Fetch current cloud instances from `driver`, classify against `membership_workers`,
    /// terminate eligible orphans via `driver.terminate_instances` up to
    /// `max_orphan_terminations_per_pass`, and return the full [`ReconcileReport`].
    ///
    /// Per-instance termination failures are recorded in [`ReconcileReport::errors`] without
    /// aborting the pass, and ghost [`ReconcileAction::GhostMarkedCloudTerminated`] entries are
    /// always emitted.
    pub fn reconcile_and_apply(
        &self,
        driver: &dyn CloudDriver,
        membership_workers: &[MembershipWorkerView],
        now_unix_ms: u64,
    ) -> Result<ReconcileReport, AutoscalerError> {
        let cloud_instances = driver.list_instances()?;
        let (live_by_instance, cloud_by_instance) =
            build_reconcile_indexes(&cloud_instances, membership_workers);

        let mut actions = Vec::new();
        let mut errors = Vec::new();
        let mut orphan_candidates: Vec<(&CloudInstance, u64)> = Vec::new();

        for (instance_id, inst) in &cloud_by_instance {
            if !is_live_cloud_state(inst.state) {
                continue;
            }
            if let Some(worker) = live_by_instance.get(instance_id) {
                actions.push(ReconcileAction::Adopted {
                    instance_id: (*instance_id).clone(),
                    worker_id: worker.worker_id,
                    lease_term: worker.lease_term,
                    state: worker.state,
                });
                continue;
            }
            let age_ms = now_unix_ms.saturating_sub(inst.launched_at_ms);
            if age_ms < self.config.join_grace_ms {
                actions.push(ReconcileAction::PendingJoin {
                    instance_id: (*instance_id).clone(),
                    shape_class: inst.shape_class,
                    launched_at_ms: inst.launched_at_ms,
                    age_ms,
                });
            } else {
                orphan_candidates.push((inst, age_ms));
            }
        }

        // Oldest orphans first so blast-radius capping behaves deterministically.
        orphan_candidates.sort_by(|(a, _), (b, _)| {
            a.launched_at_ms
                .cmp(&b.launched_at_ms)
                .then_with(|| a.instance_id.cmp(&b.instance_id))
        });

        let mut termination_attempts = 0usize;
        for (inst, age_ms) in orphan_candidates {
            if !self.config.terminate_orphans {
                actions.push(ReconcileAction::OrphanDeferredByBlastRadius {
                    instance_id: inst.instance_id.clone(),
                    shape_class: inst.shape_class,
                    launched_at_ms: inst.launched_at_ms,
                    age_ms,
                    reason: "terminate_orphans disabled by config".to_owned(),
                });
                continue;
            }
            if termination_attempts >= self.config.max_orphan_terminations_per_pass {
                actions.push(ReconcileAction::OrphanDeferredByBlastRadius {
                    instance_id: inst.instance_id.clone(),
                    shape_class: inst.shape_class,
                    launched_at_ms: inst.launched_at_ms,
                    age_ms,
                    reason: format!(
                        "exceeded max_orphan_terminations_per_pass ({})",
                        self.config.max_orphan_terminations_per_pass
                    ),
                });
                continue;
            }
            termination_attempts += 1;
            match driver.terminate_instances(std::slice::from_ref(&inst.instance_id)) {
                Ok(terminated_ids) if terminated_ids.contains(&inst.instance_id) => {
                    actions.push(ReconcileAction::OrphanTerminated {
                        instance_id: inst.instance_id.clone(),
                        shape_class: inst.shape_class,
                        launched_at_ms: inst.launched_at_ms,
                        age_ms,
                    });
                }
                Ok(_) => {
                    errors.push(ReconcileError {
                        instance_id: inst.instance_id.clone(),
                        operation: "terminate_orphan".to_owned(),
                        message: "cloud driver did not confirm termination of orphan instance"
                            .to_owned(),
                    });
                }
                Err(err) => {
                    errors.push(ReconcileError {
                        instance_id: inst.instance_id.clone(),
                        operation: "terminate_orphan".to_owned(),
                        message: err.to_string(),
                    });
                }
            }
        }

        collect_ghost_actions(membership_workers, &cloud_by_instance, &mut actions);

        Ok(ReconcileReport {
            observed_at_unix_ms: now_unix_ms,
            actions,
            errors,
        })
    }
}

fn is_live_cloud_state(state: InstanceState) -> bool {
    matches!(state, InstanceState::Pending | InstanceState::Running)
}

fn build_reconcile_indexes<'a>(
    cloud_instances: &'a [CloudInstance],
    membership_workers: &'a [MembershipWorkerView],
) -> (
    BTreeMap<&'a CloudInstanceId, &'a MembershipWorkerView>,
    BTreeMap<&'a CloudInstanceId, &'a CloudInstance>,
) {
    let mut live_by_instance: BTreeMap<&'a CloudInstanceId, &'a MembershipWorkerView> =
        BTreeMap::new();
    for worker in membership_workers {
        if worker.state.is_live() {
            // Keep the highest lease_term if duplicate records exist for the same instance.
            live_by_instance
                .entry(&worker.cloud_instance_id)
                .and_modify(|existing| {
                    if worker.lease_term > existing.lease_term {
                        *existing = worker;
                    }
                })
                .or_insert(worker);
        }
    }

    let mut cloud_by_instance: BTreeMap<&'a CloudInstanceId, &'a CloudInstance> = BTreeMap::new();
    for inst in cloud_instances {
        cloud_by_instance.insert(&inst.instance_id, inst);
    }

    (live_by_instance, cloud_by_instance)
}

fn collect_ghost_actions(
    membership_workers: &[MembershipWorkerView],
    cloud_by_instance: &BTreeMap<&CloudInstanceId, &CloudInstance>,
    actions: &mut Vec<ReconcileAction>,
) {
    let mut sorted_live: Vec<&MembershipWorkerView> = membership_workers
        .iter()
        .filter(|w| w.state.is_live())
        .collect();
    sorted_live.sort_by_key(|w| (w.worker_id, w.lease_term));

    for worker in sorted_live {
        match cloud_by_instance.get(&worker.cloud_instance_id) {
            None => {
                actions.push(ReconcileAction::GhostMarkedCloudTerminated {
                    action: MarkCloudTerminatedAction {
                        worker_id: worker.worker_id,
                        cloud_instance_id: worker.cloud_instance_id.clone(),
                        lease_term: worker.lease_term,
                    },
                    reason: "cloud instance absent from CloudDriver::list_instances".to_owned(),
                });
            }
            Some(inst) if inst.state == InstanceState::Terminated => {
                actions.push(ReconcileAction::GhostMarkedCloudTerminated {
                    action: MarkCloudTerminatedAction {
                        worker_id: worker.worker_id,
                        cloud_instance_id: worker.cloud_instance_id.clone(),
                        lease_term: worker.lease_term,
                    },
                    reason: "cloud instance reported state Terminated".to_owned(),
                });
            }
            Some(_) => {}
        }
    }
}

/// Kind of spot interruption / lifecycle notice tracked by [`SpotNoticeHub`] for deduplication.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SpotNoticeKind {
    Reclaim(SpotAction),
    Rebalance,
    HardTermination,
}

/// Structured notice pushed directly from a worker observing its local EC2 IMDSv2 endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerSpotNotice {
    pub worker_id: WorkerId,
    pub instance_id: CloudInstanceId,
    pub shape_class: ShapeClassId,
    pub kind: WorkerSpotNoticeKind,
    pub observed_at_unix_ms: u64,
}

/// Payload variants of a worker-pushed [`WorkerSpotNotice`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WorkerSpotNoticeKind {
    Reclaim {
        action: SpotAction,
        deadline_unix_ms: u64,
    },
    Rebalance {
        notice_time_unix_ms: u64,
    },
}

/// Replacement capacity demand generated when a spot worker receives an interruption or
/// rebalance notice.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ReplacementDemand {
    pub shape_class: ShapeClassId,
    pub pool: CapacityPool,
    pub count: u32,
    /// `true` for imminent reclaims / hard terminations; `false` for proactive rebalance signals.
    pub urgent: bool,
}

/// Concrete drain/recovery action produced by [`SpotNoticeHub`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SpotReactionAction {
    /// Notice-driven drain ready to pass to [`crate::DrainOrchestrator::drain_with_notice`].
    Drain(DrainTrigger),
    /// Early rebalance recommendation ready to pass to [`crate::DrainOrchestrator::handle_rebalance`].
    RebalanceCordon {
        notice_time_unix_ms: u64,
        source: NoticeSource,
    },
    /// Hard termination ready to trigger no-notice recovery.
    HardTermination {
        terminated_at_unix_ms: u64,
        reason: String,
    },
}

/// Structured reaction emitted by [`SpotNoticeHub`] for each fresh (non-duplicate) notice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpotReaction {
    pub instance_id: CloudInstanceId,
    pub worker_id: Option<WorkerId>,
    pub shape_class: Option<ShapeClassId>,
    pub source: NoticeSource,
    /// Populated with a [`DrainTrigger`] when the notice requires an immediate drain.
    pub drain_trigger: Option<DrainTrigger>,
    /// Structured reaction detail.
    pub action: SpotReactionAction,
    /// Replacement capacity demand for the affected shape class (when shape class is known).
    pub replacement_demand: Option<ReplacementDemand>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RegisteredInstanceMeta {
    worker_id: Option<WorkerId>,
    shape_class: ShapeClassId,
    pool: CapacityPool,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct SpotDedupKey {
    instance_id: CloudInstanceId,
    kind: SpotNoticeKind,
    timestamp_unix_ms: u64,
}

/// Centralized ingestion and deduplication hub for worker-pushed IMDSv2 spot notices and
/// AWS EventBridge [`CloudEvent`]s.
///
/// Deduplicates across both sources by `(instance_id, kind, deadline_or_notice_time)` with
/// bounded FIFO retention so memory stays strictly bounded over long-running controller lifetimes.
#[derive(Clone, Debug)]
pub struct SpotNoticeHub {
    max_dedup_entries: usize,
    seen_set: HashSet<SpotDedupKey>,
    seen_order: VecDeque<SpotDedupKey>,
    instances: BTreeMap<CloudInstanceId, RegisteredInstanceMeta>,
    total_ingested: u64,
    total_deduplicated: u64,
    total_reactions: u64,
}

impl Default for SpotNoticeHub {
    fn default() -> Self {
        Self::new(DEFAULT_SPOT_DEDUP_CAPACITY)
    }
}

impl SpotNoticeHub {
    /// Construct a hub retaining at most `max_dedup_entries` deduplication keys (clamped to `>= 1`).
    pub fn new(max_dedup_entries: usize) -> Self {
        let cap = max_dedup_entries.max(1);
        Self {
            max_dedup_entries: cap,
            seen_set: HashSet::with_capacity(cap.min(1024)),
            seen_order: VecDeque::with_capacity(cap.min(1024)),
            instances: BTreeMap::new(),
            total_ingested: 0,
            total_deduplicated: 0,
            total_reactions: 0,
        }
    }

    /// Register instance metadata so EventBridge events (which carry only `instance_id`) resolve
    /// `worker_id`, `shape_class`, and `pool` for [`SpotReaction`].
    pub fn register_instance(
        &mut self,
        instance_id: CloudInstanceId,
        worker_id: Option<WorkerId>,
        shape_class: ShapeClassId,
        pool: CapacityPool,
    ) {
        self.instances.insert(
            instance_id,
            RegisteredInstanceMeta {
                worker_id,
                shape_class,
                pool,
            },
        );
    }

    /// Remove instance metadata after termination / departure.
    pub fn unregister_instance(&mut self, instance_id: &CloudInstanceId) {
        self.instances.remove(instance_id);
    }

    pub fn max_dedup_entries(&self) -> usize {
        self.max_dedup_entries
    }

    pub fn dedup_cache_len(&self) -> usize {
        self.seen_set.len()
    }

    pub fn total_ingested(&self) -> u64 {
        self.total_ingested
    }

    pub fn total_deduplicated(&self) -> u64 {
        self.total_deduplicated
    }

    pub fn total_reactions(&self) -> u64 {
        self.total_reactions
    }

    /// Ingest a raw IMDSv2 `spot/instance-action` JSON payload pushed by a worker.
    pub fn ingest_imds_spot_action_payload(
        &mut self,
        worker_id: WorkerId,
        instance_id: CloudInstanceId,
        shape_class: ShapeClassId,
        body: &str,
        detected_at_unix_ms: u64,
    ) -> Result<Option<SpotReaction>, AutoscalerError> {
        let parsed = parse_imds_spot_action(instance_id.clone(), body, detected_at_unix_ms)?;
        Ok(self.ingest_worker_notice(WorkerSpotNotice {
            worker_id,
            instance_id,
            shape_class,
            kind: WorkerSpotNoticeKind::Reclaim {
                action: parsed.action,
                deadline_unix_ms: parsed.deadline_unix_ms,
            },
            observed_at_unix_ms: detected_at_unix_ms,
        }))
    }

    /// Ingest a raw IMDSv2 `events/recommendations/rebalance` JSON payload pushed by a worker.
    pub fn ingest_imds_rebalance_payload(
        &mut self,
        worker_id: WorkerId,
        instance_id: CloudInstanceId,
        shape_class: ShapeClassId,
        body: &str,
        observed_at_unix_ms: u64,
    ) -> Result<Option<SpotReaction>, AutoscalerError> {
        let parsed = parse_imds_rebalance(instance_id.clone(), body)?;
        Ok(self.ingest_worker_notice(WorkerSpotNotice {
            worker_id,
            instance_id,
            shape_class,
            kind: WorkerSpotNoticeKind::Rebalance {
                notice_time_unix_ms: parsed.notice_time_unix_ms,
            },
            observed_at_unix_ms,
        }))
    }

    /// Ingest a structured worker-pushed IMDSv2 [`WorkerSpotNotice`].
    pub fn ingest_worker_notice(&mut self, notice: WorkerSpotNotice) -> Option<SpotReaction> {
        self.total_ingested = self.total_ingested.saturating_add(1);
        let pool = self
            .instances
            .get(&notice.instance_id)
            .map_or(CapacityPool::Spot, |m| m.pool);

        match notice.kind {
            WorkerSpotNoticeKind::Reclaim {
                action,
                deadline_unix_ms,
            } => {
                let key = SpotDedupKey {
                    instance_id: notice.instance_id.clone(),
                    kind: SpotNoticeKind::Reclaim(action),
                    timestamp_unix_ms: deadline_unix_ms,
                };
                if !self.record_fresh(key) {
                    return None;
                }
                let trigger = DrainTrigger::SpotReclaimNotice {
                    deadline_unix_ms,
                    source: NoticeSource::ImdsV2,
                };
                self.total_reactions = self.total_reactions.saturating_add(1);
                Some(SpotReaction {
                    instance_id: notice.instance_id,
                    worker_id: Some(notice.worker_id),
                    shape_class: Some(notice.shape_class),
                    source: NoticeSource::ImdsV2,
                    drain_trigger: Some(trigger.clone()),
                    action: SpotReactionAction::Drain(trigger),
                    replacement_demand: Some(ReplacementDemand {
                        shape_class: notice.shape_class,
                        pool,
                        count: 1,
                        urgent: true,
                    }),
                })
            }
            WorkerSpotNoticeKind::Rebalance {
                notice_time_unix_ms,
            } => {
                let key = SpotDedupKey {
                    instance_id: notice.instance_id.clone(),
                    kind: SpotNoticeKind::Rebalance,
                    timestamp_unix_ms: notice_time_unix_ms,
                };
                if !self.record_fresh(key) {
                    return None;
                }
                self.total_reactions = self.total_reactions.saturating_add(1);
                Some(SpotReaction {
                    instance_id: notice.instance_id,
                    worker_id: Some(notice.worker_id),
                    shape_class: Some(notice.shape_class),
                    source: NoticeSource::ImdsV2,
                    drain_trigger: None,
                    action: SpotReactionAction::RebalanceCordon {
                        notice_time_unix_ms,
                        source: NoticeSource::ImdsV2,
                    },
                    replacement_demand: Some(ReplacementDemand {
                        shape_class: notice.shape_class,
                        pool,
                        count: 1,
                        urgent: false,
                    }),
                })
            }
        }
    }

    /// Parse and ingest a raw AWS EventBridge JSON payload.
    pub fn ingest_eventbridge_payload(
        &mut self,
        payload: &str,
        detected_at_unix_ms: u64,
    ) -> Result<Option<SpotReaction>, AutoscalerError> {
        let event = parse_eventbridge_event(payload, detected_at_unix_ms)?;
        Ok(self.ingest_cloud_event(&event))
    }

    /// Ingest a [`CloudEvent`] (typically from EventBridge or [`CloudDriver::poll_events`]).
    pub fn ingest_cloud_event(&mut self, event: &CloudEvent) -> Option<SpotReaction> {
        match event {
            CloudEvent::ReclaimNotice(notice) => {
                self.total_ingested = self.total_ingested.saturating_add(1);
                let key = SpotDedupKey {
                    instance_id: notice.instance_id.clone(),
                    kind: SpotNoticeKind::Reclaim(notice.action),
                    timestamp_unix_ms: notice.deadline_unix_ms,
                };
                if !self.record_fresh(key) {
                    return None;
                }
                let meta = self.instances.get(&notice.instance_id);
                let worker_id = notice.worker_id.or_else(|| meta.and_then(|m| m.worker_id));
                let shape_class = meta.map(|m| m.shape_class);
                let pool = meta.map_or(CapacityPool::Spot, |m| m.pool);
                let trigger = DrainTrigger::SpotReclaimNotice {
                    deadline_unix_ms: notice.deadline_unix_ms,
                    source: notice.source,
                };
                self.total_reactions = self.total_reactions.saturating_add(1);
                Some(SpotReaction {
                    instance_id: notice.instance_id.clone(),
                    worker_id,
                    shape_class,
                    source: notice.source,
                    drain_trigger: Some(trigger.clone()),
                    action: SpotReactionAction::Drain(trigger),
                    replacement_demand: shape_class.map(|sc| ReplacementDemand {
                        shape_class: sc,
                        pool,
                        count: 1,
                        urgent: true,
                    }),
                })
            }
            CloudEvent::RebalanceRecommendation(rec) => {
                self.total_ingested = self.total_ingested.saturating_add(1);
                let key = SpotDedupKey {
                    instance_id: rec.instance_id.clone(),
                    kind: SpotNoticeKind::Rebalance,
                    timestamp_unix_ms: rec.notice_time_unix_ms,
                };
                if !self.record_fresh(key) {
                    return None;
                }
                let meta = self.instances.get(&rec.instance_id);
                let worker_id = rec.worker_id.or_else(|| meta.and_then(|m| m.worker_id));
                let shape_class = meta.map(|m| m.shape_class);
                let pool = meta.map_or(CapacityPool::Spot, |m| m.pool);
                self.total_reactions = self.total_reactions.saturating_add(1);
                Some(SpotReaction {
                    instance_id: rec.instance_id.clone(),
                    worker_id,
                    shape_class,
                    source: rec.source,
                    drain_trigger: None,
                    action: SpotReactionAction::RebalanceCordon {
                        notice_time_unix_ms: rec.notice_time_unix_ms,
                        source: rec.source,
                    },
                    replacement_demand: shape_class.map(|sc| ReplacementDemand {
                        shape_class: sc,
                        pool,
                        count: 1,
                        urgent: false,
                    }),
                })
            }
            CloudEvent::InstanceTerminated {
                instance_id,
                worker_id,
                terminated_at_unix_ms,
                reason,
            } => {
                self.total_ingested = self.total_ingested.saturating_add(1);
                let key = SpotDedupKey {
                    instance_id: instance_id.clone(),
                    kind: SpotNoticeKind::HardTermination,
                    timestamp_unix_ms: *terminated_at_unix_ms,
                };
                if !self.record_fresh(key) {
                    return None;
                }
                let meta = self.instances.get(instance_id);
                let resolved_worker = (*worker_id).or_else(|| meta.and_then(|m| m.worker_id));
                let shape_class = meta.map(|m| m.shape_class);
                let pool = meta.map_or(CapacityPool::Spot, |m| m.pool);
                self.total_reactions = self.total_reactions.saturating_add(1);
                Some(SpotReaction {
                    instance_id: instance_id.clone(),
                    worker_id: resolved_worker,
                    shape_class,
                    source: NoticeSource::EventBridge,
                    drain_trigger: None,
                    action: SpotReactionAction::HardTermination {
                        terminated_at_unix_ms: *terminated_at_unix_ms,
                        reason: reason.clone(),
                    },
                    replacement_demand: shape_class.map(|sc| ReplacementDemand {
                        shape_class: sc,
                        pool,
                        count: 1,
                        urgent: true,
                    }),
                })
            }
            CloudEvent::InstanceStateChanged { .. } => None,
        }
    }

    fn record_fresh(&mut self, key: SpotDedupKey) -> bool {
        if self.seen_set.contains(&key) {
            self.total_deduplicated = self.total_deduplicated.saturating_add(1);
            return false;
        }
        while self.seen_set.len() >= self.max_dedup_entries {
            if let Some(evicted) = self.seen_order.pop_front() {
                self.seen_set.remove(&evicted);
            } else {
                break;
            }
        }
        self.seen_set.insert(key.clone());
        self.seen_order.push_back(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use crate::cloud::{RebalanceRecommendation, ReclaimNotice, TerminationConfirmation};
    use crate::signals::{Locality, ShapeClassSpec};

    struct MockCloudDriver {
        instances: Mutex<Vec<CloudInstance>>,
        terminated: Mutex<Vec<CloudInstanceId>>,
        fail_ids: HashSet<CloudInstanceId>,
    }

    impl MockCloudDriver {
        fn new(instances: Vec<CloudInstance>) -> Self {
            Self {
                instances: Mutex::new(instances),
                terminated: Mutex::new(Vec::new()),
                fail_ids: HashSet::new(),
            }
        }

        fn with_fail_ids(mut self, fail_ids: Vec<CloudInstanceId>) -> Self {
            self.fail_ids = fail_ids.into_iter().collect();
            self
        }

        fn terminated_ids(&self) -> Vec<CloudInstanceId> {
            self.terminated.lock().expect("lock").clone()
        }
    }

    impl CloudDriver for MockCloudDriver {
        fn name(&self) -> &str {
            "mock-reconcile"
        }

        fn launch_instances(
            &self,
            _spec: &ShapeClassSpec,
            _count: u32,
            _locality_hint: Option<&Locality>,
        ) -> Result<Vec<CloudInstance>, AutoscalerError> {
            Ok(Vec::new())
        }

        fn terminate_instances(
            &self,
            instance_ids: &[CloudInstanceId],
        ) -> Result<Vec<CloudInstanceId>, AutoscalerError> {
            let mut accepted = Vec::new();
            for id in instance_ids {
                if self.fail_ids.contains(id) {
                    return Err(AutoscalerError::CloudDriver(format!(
                        "simulated EC2 API failure for {}",
                        id.as_str()
                    )));
                }
                self.terminated.lock().expect("lock").push(id.clone());
                accepted.push(id.clone());
            }
            Ok(accepted)
        }

        fn list_instances(&self) -> Result<Vec<CloudInstance>, AutoscalerError> {
            Ok(self.instances.lock().expect("lock").clone())
        }

        fn poll_events(&self) -> Result<Vec<CloudEvent>, AutoscalerError> {
            Ok(Vec::new())
        }

        fn confirm_terminated(
            &self,
            instance_id: &CloudInstanceId,
        ) -> Result<TerminationConfirmation, AutoscalerError> {
            Ok(TerminationConfirmation {
                instance_id: instance_id.clone(),
                confirmed_terminated: false,
                state: InstanceState::Running,
                checked_at_unix_ms: 0,
                reason: None,
            })
        }
    }

    fn sample_instance(
        id: &str,
        shape_class: ShapeClassId,
        state: InstanceState,
        launched_at_ms: u64,
    ) -> CloudInstance {
        CloudInstance {
            instance_id: CloudInstanceId::new(id),
            shape_class,
            pool: CapacityPool::Spot,
            locality: Locality::new("us-east-1", "us-east-1a", "vpc-1"),
            state,
            launched_at_ms,
            private_ip: Some("10.0.0.10".to_owned()),
        }
    }

    fn sample_worker(
        worker_id: WorkerId,
        instance_id: &str,
        lease_term: LeaseTerm,
        state: MembershipWorkerState,
    ) -> MembershipWorkerView {
        MembershipWorkerView {
            worker_id,
            cloud_instance_id: CloudInstanceId::new(instance_id),
            lease_term,
            joined_at_unix_ms: 1_000,
            state,
        }
    }

    #[test]
    fn startup_reconcile_adopts_live_and_draining_and_respects_pending_join_grace() {
        let now = 500_000;
        let driver = MockCloudDriver::new(vec![
            sample_instance("i-live", 1, InstanceState::Running, 100_000),
            sample_instance("i-draining", 1, InstanceState::Running, 100_000),
            sample_instance("i-fresh", 2, InstanceState::Pending, 450_000),
        ]);
        let workers = vec![
            sample_worker(10, "i-live", LeaseTerm(3), MembershipWorkerState::Active),
            sample_worker(
                11,
                "i-draining",
                LeaseTerm(7),
                MembershipWorkerState::Draining,
            ),
        ];

        let reconciler = CloudReconciler::new(ReconcileConfig {
            join_grace_ms: 120_000,
            max_orphan_terminations_per_pass: 4,
            terminate_orphans: true,
        });
        let report = reconciler
            .reconcile_and_apply(&driver, &workers, now)
            .expect("reconcile");

        assert_eq!(report.adopted_count(), 2);
        assert_eq!(report.pending_join_count(), 1);
        assert_eq!(report.orphans_terminated_count(), 0);
        assert_eq!(report.ghosts_marked_count(), 0);
        assert!(driver.terminated_ids().is_empty());
    }

    #[test]
    fn orphan_termination_enforces_blast_radius_cap_and_oldest_first() {
        let now = 1_000_000;
        let driver = MockCloudDriver::new(vec![
            sample_instance("i-orphan-new", 1, InstanceState::Running, 800_000),
            sample_instance("i-orphan-oldest", 1, InstanceState::Running, 100_000),
            sample_instance("i-orphan-mid", 1, InstanceState::Running, 400_000),
        ]);

        let reconciler = CloudReconciler::new(ReconcileConfig {
            join_grace_ms: 60_000,
            max_orphan_terminations_per_pass: 2,
            terminate_orphans: true,
        });
        let report = reconciler
            .reconcile_and_apply(&driver, &[], now)
            .expect("reconcile");

        assert_eq!(report.orphans_terminated_count(), 2);
        assert_eq!(report.orphans_deferred_count(), 1);
        assert_eq!(
            driver.terminated_ids(),
            vec![
                CloudInstanceId::new("i-orphan-oldest"),
                CloudInstanceId::new("i-orphan-mid"),
            ]
        );
        assert!(report.actions.iter().any(|a| matches!(
            a,
            ReconcileAction::OrphanDeferredByBlastRadius { instance_id, .. }
                if instance_id.as_str() == "i-orphan-new"
        )));
    }

    #[test]
    fn terminate_orphans_false_defers_all_orphans_without_cloud_calls() {
        let now = 1_000_000;
        let driver = MockCloudDriver::new(vec![sample_instance(
            "i-orphan-1",
            1,
            InstanceState::Running,
            100_000,
        )]);
        let reconciler = CloudReconciler::new(ReconcileConfig {
            join_grace_ms: 60_000,
            max_orphan_terminations_per_pass: 10,
            terminate_orphans: false,
        });
        let report = reconciler
            .reconcile_and_apply(&driver, &[], now)
            .expect("reconcile");

        assert_eq!(report.orphans_terminated_count(), 0);
        assert_eq!(report.orphans_deferred_count(), 1);
        assert!(driver.terminated_ids().is_empty());
    }

    #[test]
    fn ghost_workers_emit_lease_term_fenced_actions_and_per_instance_errors_do_not_abort() {
        let now = 1_000_000;
        let driver = MockCloudDriver::new(vec![
            sample_instance("i-fail-orphan", 1, InstanceState::Running, 100_000),
            sample_instance("i-ok-orphan", 1, InstanceState::Running, 200_000),
            sample_instance("i-term-ghost", 1, InstanceState::Terminated, 100_000),
        ])
        .with_fail_ids(vec![CloudInstanceId::new("i-fail-orphan")]);

        let workers = vec![
            sample_worker(
                20,
                "i-term-ghost",
                LeaseTerm(5),
                MembershipWorkerState::Active,
            ),
            sample_worker(
                21,
                "i-missing-ghost",
                LeaseTerm(9),
                MembershipWorkerState::Draining,
            ),
            sample_worker(
                22,
                "i-departed",
                LeaseTerm(2),
                MembershipWorkerState::Departed,
            ),
        ];

        let reconciler = CloudReconciler::new(ReconcileConfig {
            join_grace_ms: 60_000,
            max_orphan_terminations_per_pass: 4,
            terminate_orphans: true,
        });
        let report = reconciler
            .reconcile_and_apply(&driver, &workers, now)
            .expect("reconcile");

        assert!(report.has_errors());
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].instance_id.as_str(), "i-fail-orphan");
        // Second orphan still terminated despite first failing.
        assert_eq!(report.orphans_terminated_count(), 1);
        assert_eq!(
            driver.terminated_ids(),
            vec![CloudInstanceId::new("i-ok-orphan")]
        );

        // Both live/draining ghosts emitted with exact LeaseTerm fencing; Departed ignored.
        let ghosts = report.ghost_mark_actions();
        assert_eq!(ghosts.len(), 2);
        assert_eq!(
            ghosts[0],
            MarkCloudTerminatedAction {
                worker_id: 20,
                cloud_instance_id: CloudInstanceId::new("i-term-ghost"),
                lease_term: LeaseTerm(5),
            }
        );
        assert_eq!(
            ghosts[1],
            MarkCloudTerminatedAction {
                worker_id: 21,
                cloud_instance_id: CloudInstanceId::new("i-missing-ghost"),
                lease_term: LeaseTerm(9),
            }
        );
    }

    #[test]
    fn spot_notice_hub_deduplicates_imds_and_eventbridge_and_bounds_retention() {
        let mut hub = SpotNoticeHub::new(2);
        hub.register_instance(
            CloudInstanceId::new("i-spot-1"),
            Some(42),
            7,
            CapacityPool::Spot,
        );

        let imds_body = r#"{"action":"terminate","time":"2026-11-30T12:02:00Z"}"#;
        let r1 = hub
            .ingest_imds_spot_action_payload(
                42,
                CloudInstanceId::new("i-spot-1"),
                7,
                imds_body,
                1_796_039_999_000,
            )
            .expect("parse imds")
            .expect("fresh reaction");

        assert_eq!(r1.worker_id, Some(42));
        assert_eq!(r1.shape_class, Some(7));
        assert_eq!(r1.source, NoticeSource::ImdsV2);
        let expected_deadline = crate::json::parse_rfc3339_unix_ms("2026-11-30T12:02:00Z").unwrap();
        assert_eq!(
            r1.drain_trigger,
            Some(DrainTrigger::SpotReclaimNotice {
                deadline_unix_ms: expected_deadline,
                source: NoticeSource::ImdsV2,
            })
        );
        assert_eq!(
            r1.replacement_demand,
            Some(ReplacementDemand {
                shape_class: 7,
                pool: CapacityPool::Spot,
                count: 1,
                urgent: true,
            })
        );

        // Same interruption arriving via EventBridge must be deduplicated.
        let eb_event = CloudEvent::ReclaimNotice(ReclaimNotice {
            instance_id: CloudInstanceId::new("i-spot-1"),
            worker_id: None,
            action: SpotAction::Terminate,
            deadline_unix_ms: expected_deadline,
            detected_at_unix_ms: 1_796_040_000_000,
            source: NoticeSource::EventBridge,
        });
        assert!(hub.ingest_cloud_event(&eb_event).is_none());
        assert_eq!(hub.total_deduplicated(), 1);

        // Rebalance recommendation for same instance is a distinct kind -> fresh reaction.
        let reb_event = CloudEvent::RebalanceRecommendation(RebalanceRecommendation {
            instance_id: CloudInstanceId::new("i-spot-1"),
            worker_id: None,
            notice_time_unix_ms: 1_796_039_900_000,
            source: NoticeSource::EventBridge,
        });
        let r2 = hub.ingest_cloud_event(&reb_event).expect("fresh rebalance");
        assert!(r2.drain_trigger.is_none());
        assert_eq!(
            r2.replacement_demand,
            Some(ReplacementDemand {
                shape_class: 7,
                pool: CapacityPool::Spot,
                count: 1,
                urgent: false,
            })
        );

        // Bounded retention: inserting a 3rd distinct key evicts the oldest so cache stays at 2.
        let r3 = hub
            .ingest_imds_rebalance_payload(
                99,
                CloudInstanceId::new("i-spot-2"),
                8,
                r#"{"noticeTime":"2026-11-30T12:05:00Z"}"#,
                1_796_040_000_000,
            )
            .expect("parse rebalance")
            .expect("fresh");
        assert_eq!(r3.shape_class, Some(8));
        assert_eq!(hub.dedup_cache_len(), 2);
        assert_eq!(hub.total_reactions(), 3);
    }
}
