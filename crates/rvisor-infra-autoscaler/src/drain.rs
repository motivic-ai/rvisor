//! Spot reclaim notice handling, rebalance cordoning, smallest-residue-first stop-and-resume
//! drain, no-notice rollback recovery, on-demand preemption of spot, and drain scoreboard.
//!
//! Implements the completeness-first rules of `design-notes/spot.md` (M5 Demo 6):
//! - Rebalance recommendation: cordon new spawns + tighten pass interval without forced drain.
//! - Reclaim notice with deadline `T`:
//!   1. Cordon immediately (`drain_until_ms = T`) and flush exit outbox.
//!   2. Batch-place all non-`Terminate` jobs preferring `VPC -> AZ -> region` (with cross-pool
//!      hardware-compatible spillover for `JobTier::Spot` onto `OnDemand` workers when spot
//!      capacity is exhausted, while `JobTier::OnDemand` never sees reclaimable workers).
//!   3. Drain smallest residue first (`dirty_bytes` ascending) via stop-snapshot + resume.
//!   4. Zero spare capacity falls back to `stopped_with_snapshot` (never a loss).
//!   5. Hitting `deadline - reserve` falls back to the job's last committed pass (`Spot` only;
//!      `OnDemand` jobs are never silently rolled back).
//! - No-notice reclaim / hard kill: cloud-confirmed termination or lease expiration recovers
//!   every `Spot` `Move`/`Stop` job from its last committed pass (`lost == 0`, rollback <= 1 pass).
//! - Per-`(worker_id, lease_term)` lifecycle idempotency prevents duplicate IMDS/EventBridge
//!   notices or late termination notifications from double-draining or rolling back migrated jobs.
//! - On-demand preemption of spot: drives preempted spot jobs through the exact same drain engine.

use std::collections::BTreeMap;

use rvisor_infra_scheduler::check_host_guardrails;
use rvisor_protocol::{
    BlobId, Digest, HostProbe, JobId, JobRuntime, JobTier, LeaseTerm, PlacementEpoch,
    PreemptionOutcome, ShapeClassId, TenantId, WorkerId, format_worker_id,
};

use crate::cloud::{CloudDriver, CloudInstanceId, NoticeSource};
use crate::error::AutoscalerError;
use crate::signals::{HardwareProfile, Locality, LocalityTier};

/// Default safety reserve before reclaim deadline `T` (10 seconds).
pub const DEFAULT_DRAIN_RESERVE_MS: u64 = 10_000;

/// Default minimum pass interval allowed when tightening on a rebalance recommendation (2 seconds).
pub const DEFAULT_MIN_REBALANCE_PASS_INTERVAL_MS: u64 = 2_000;

/// Kind of guest `maintenance` attribute event (`contracts.md` section 11).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MaintenanceKind {
    Migrate,
    Pause,
    Terminate,
    Renumber,
}

impl MaintenanceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Migrate => "migrate",
            Self::Pause => "pause",
            Self::Terminate => "terminate",
            Self::Renumber => "renumber",
        }
    }
}

/// Guest-visible maintenance notice formatted for `/run/rvisor/maintenance` (`contracts.md` section 11).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceNotice {
    pub event_id: u64,
    pub kind: MaintenanceKind,
    pub deadline_unix_ms: u64,
}

impl MaintenanceNotice {
    /// Format as `<id> <migrate|pause|terminate|renumber> <remaining_ms>`.
    pub fn format_line(&self, now_unix_ms: u64) -> String {
        let remaining_ms = self.deadline_unix_ms.saturating_sub(now_unix_ms);
        format!("{} {} {}", self.event_id, self.kind.as_str(), remaining_ms)
    }
}

/// Exposure budget check for a reclaimable worker (`spot.md`: "The rule for reclaimable workers").
///
/// Invariant: `dirty_bytes <= drain_rate_bytes_per_sec * (notice_ms - reserve_ms) / 1000`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExposureBudget {
    /// Total unshipped bytes across all non-`Terminate` jobs on the worker.
    pub dirty_bytes: u64,
    /// Measured worker upload / drain rate in bytes per second.
    pub drain_rate_bytes_per_sec: u64,
    /// Provider reclaim notice window in milliseconds.
    pub notice_ms: u64,
    /// Reserve margin kept before the deadline in milliseconds.
    pub reserve_ms: u64,
}

impl ExposureBudget {
    /// Maximum exposure in bytes permitted under the spot invariant.
    pub fn max_exposure_bytes(&self) -> u64 {
        let usable_ms = self.notice_ms.saturating_sub(self.reserve_ms);
        ((u128::from(self.drain_rate_bytes_per_sec) * u128::from(usable_ms)) / 1000)
            .min(u128::from(u64::MAX)) as u64
    }

    /// Returns `true` when current unshipped residue fits inside the worker's drain budget.
    pub fn within_invariant(&self) -> bool {
        self.dirty_bytes <= self.max_exposure_bytes()
    }

    /// Estimate upload duration in milliseconds for `bytes` at `drain_rate_bytes_per_sec`.
    pub fn estimated_upload_ms(&self, bytes: u64) -> u64 {
        if bytes == 0 {
            return 0;
        }
        if self.drain_rate_bytes_per_sec == 0 {
            return u64::MAX;
        }
        let num = u128::from(bytes) * 1000;
        let den = u128::from(self.drain_rate_bytes_per_sec);
        num.div_ceil(den).min(u128::from(u64::MAX)) as u64
    }
}

/// Last durable pass manifest committed by a job's periodic pass timer (`spot.md`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CommittedPass {
    pub manifest: BlobId,
    pub committed_at_unix_ms: u64,
}

/// Snapshot of a job currently running on a worker subject to drain or hard loss.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostedJob {
    pub job_id: JobId,
    pub tenant_id: TenantId,
    pub shape_class: ShapeClassId,
    /// Optional pool-independent hardware compatibility profile enabling `JobTier::Spot`
    /// spillover onto compatible `OnDemand` workers when spot capacity is exhausted (M4).
    pub hardware: Option<HardwareProfile>,
    pub runtime: JobRuntime,
    pub tier: JobTier,
    pub preemption_outcome: PreemptionOutcome,
    pub epoch: PlacementEpoch,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    /// Unshipped dirty residue bytes (memory + table pages + file deltas + GPU state).
    pub dirty_bytes: u64,
    /// Whether this job's GPU/runtime state supports checkpointing (`false` -> must terminate on Spot).
    pub checkpointable: bool,
    /// Warden build digest currently hosting the job (`spot.md` compatibility check).
    pub warden_build_digest: Digest,
    /// Last durable pass committed to object storage (restart point on timeout / hard kill).
    pub last_committed_pass: Option<CommittedPass>,
    /// Configured pass interval in milliseconds.
    pub pass_interval_ms: u64,
    /// If `true`, job cannot move outside its current region (falls back to stopped snapshot).
    pub region_pinned: bool,
}

impl HostedJob {
    /// Effective preemption outcome enforcing `spot.md` runtime, tier, and checkpointability rules.
    ///
    /// [`JobRuntime::Bare`] jobs cannot be checkpointed or moved and always take `Terminate`
    /// regardless of tier, and so do [`JobRuntime::Vivid`] jobs until the monitor has a
    /// snapshot: their worker answers a stop or move request `NotCheckpointable`. Under
    /// [`JobRuntime::Rvisor`], [`JobTier::OnDemand`] jobs are never
    /// ended by preemption policy and always take `Move` during planned drains, while
    /// non-checkpointable reclaimable ([`JobTier::Spot`] / [`JobTier::Batch`]) jobs can only
    /// take `Terminate`.
    pub fn effective_outcome(&self) -> PreemptionOutcome {
        match self.runtime {
            JobRuntime::Bare | JobRuntime::Vivid => PreemptionOutcome::Terminate,
            JobRuntime::Rvisor => match self.tier {
                JobTier::OnDemand => PreemptionOutcome::Move,
                JobTier::Spot | JobTier::Batch => {
                    if !self.checkpointable {
                        PreemptionOutcome::Terminate
                    } else {
                        self.preemption_outcome
                    }
                }
            },
        }
    }
}

/// State of the source worker being drained or recovered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceWorkerState {
    pub worker_id: WorkerId,
    pub instance_id: Option<CloudInstanceId>,
    pub lease_term: LeaseTerm,
    pub shape_class: ShapeClassId,
    pub locality: Locality,
    pub reclaimable: bool,
    pub drain_rate_bytes_per_sec: u64,
    pub pass_interval_ms: u64,
    pub pending_exits: u32,
    pub jobs: Vec<HostedJob>,
}

/// Candidate destination worker for move batch placement during drain or recovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerDrainTarget {
    pub worker_id: WorkerId,
    pub shape_class: ShapeClassId,
    /// Optional pool-independent hardware compatibility profile (arch, KVM, GPU model/count).
    pub hardware: Option<HardwareProfile>,
    pub locality: Locality,
    pub probe: HostProbe,
    pub draining: bool,
    pub rebalance_cordoned: bool,
    pub free_cpu_millis: u32,
    pub free_memory_mib: u32,
    pub active_jobs: u32,
    /// Additional warden builds already cached locally on this target worker.
    pub available_warden_builds: Vec<Digest>,
}

impl WorkerDrainTarget {
    pub fn has_warden_build(&self, build: &Digest) -> bool {
        self.probe.warden_build_digest == *build || self.available_warden_builds.contains(build)
    }
}

/// Per-`(worker_id, lease_term)` lifecycle state tracked by [`DrainOrchestrator`] for idempotency (B2).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WorkerDrainLifecycle {
    /// Early rebalance recommendation processed (cordoned + tightened pass interval).
    RebalanceCordoned { tightened_pass_interval_ms: u64 },
    /// Planned or notice-driven drain completed for this worker session.
    Drained,
    /// No-notice hard-kill recovery completed for this worker session.
    Recovered,
}

/// Trigger initiating a planned or notice-driven drain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DrainTrigger {
    SpotReclaimNotice {
        deadline_unix_ms: u64,
        source: NoticeSource,
    },
    OnDemandPreemption {
        deadline_unix_ms: u64,
        requesting_job_id: Option<JobId>,
    },
    HostMaintenance {
        deadline_unix_ms: u64,
        reason: String,
    },
    ScaleDown {
        deadline_unix_ms: u64,
    },
}

impl DrainTrigger {
    pub fn deadline_unix_ms(&self) -> u64 {
        match self {
            Self::SpotReclaimNotice {
                deadline_unix_ms, ..
            }
            | Self::OnDemandPreemption {
                deadline_unix_ms, ..
            }
            | Self::HostMaintenance {
                deadline_unix_ms, ..
            }
            | Self::ScaleDown { deadline_unix_ms } => *deadline_unix_ms,
        }
    }

    pub fn kind(&self) -> DrainTriggerKind {
        match self {
            Self::SpotReclaimNotice { .. } => DrainTriggerKind::SpotReclaimNotice,
            Self::OnDemandPreemption { .. } => DrainTriggerKind::OnDemandPreemption,
            Self::HostMaintenance { .. } => DrainTriggerKind::HostMaintenance,
            Self::ScaleDown { .. } => DrainTriggerKind::ScaleDown,
        }
    }
}

/// Trigger initiating immediate no-notice recovery of a vanished worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HardLossTrigger {
    /// Cloud provider affirmatively confirmed the instance is terminated (faster than lease expiry).
    CloudConfirmedTermination {
        instance_id: CloudInstanceId,
        confirmed_at_unix_ms: u64,
    },
    /// Worker membership lease elapsed without heartbeat.
    LeaseExpired { expired_at_unix_ms: u64 },
}

/// Summary kind stored in [`DrainReport`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DrainTriggerKind {
    SpotReclaimNotice,
    OnDemandPreemption,
    HostMaintenance,
    ScaleDown,
    NoNoticeCloudConfirmed,
    NoNoticeLeaseExpired,
}

/// Result of cordoning a worker and flushing its exit outbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CordonAck {
    pub accepted: bool,
    pub flushed_exits: u32,
}

/// Outcome of handling an early AWS rebalance recommendation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RebalanceOutcome {
    pub worker_id: WorkerId,
    pub cordoned: bool,
    pub previous_pass_interval_ms: u64,
    pub tightened_pass_interval_ms: u64,
    /// Rebalance recommendations never force-drain active jobs (`spot.md`).
    pub drained_jobs: usize,
    /// `true` when this worker session was already cordoned/drained/recovered (idempotent no-op).
    pub duplicate_suppressed: bool,
}

/// Outcome of attempting to stop-snapshot and upload a job's dirty residue before the cutoff.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnapshotUploadOutcome {
    /// Final residue uploaded durably before the cutoff; `manifest` is zero-rollback current state.
    Committed {
        manifest: BlobId,
        duration_ms: u64,
        bytes_uploaded: u64,
    },
    /// Upload could not finish before `deadline - reserve`; fall back to last committed pass.
    DeadlineExceeded { elapsed_ms: u64 },
    /// Worker died mid-drain; fall back this job and all remaining jobs to last committed pass.
    WorkerVanished { reason: String },
}

/// Final disposition of one job handled by [`DrainOrchestrator`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum JobDrainDisposition {
    /// Moved and resumed on a target worker with zero rollback.
    ContinuedWithoutRollback,
    /// Resumed on a target worker from its last committed pass manifest.
    ContinuedAfterRollback,
    /// Cleanly stopped with a durable snapshot (zero rollback, e.g. `Stop` or zero spare compute).
    StoppedWithSnapshot,
    /// Stopped with its last committed pass snapshot after timeout / hard kill with no spare compute.
    StoppedWithRollbackSnapshot,
    /// Terminated per `PreemptionOutcome::Terminate` (or non-checkpointable GPU policy).
    TerminatedByPolicy,
    /// Lost because neither final snapshot nor a prior committed pass existed.
    Lost,
}

/// Per-job audit record in [`DrainReport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobDrainOutcome {
    pub job_id: JobId,
    pub disposition: JobDrainDisposition,
    pub dirty_bytes: u64,
    pub target_worker: Option<WorkerId>,
    pub locality_tier: Option<LocalityTier>,
    pub manifest: Option<BlobId>,
    pub rollback_age_ms: u64,
}

/// Complete drain scoreboard report matching `design-notes/spot.md`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DrainReport {
    pub worker_id: WorkerId,
    pub trigger: DrainTriggerKind,
    pub cordoned: bool,
    /// `true` when this worker session was already drained or recovered (idempotent no-op; B2).
    pub duplicate_suppressed: bool,
    pub flushed_exits: u32,
    /// Total dirty residue across non-`Terminate` jobs (excluding `Terminate` per `spot.md`).
    pub exposure_bytes_excluding_terminate: u64,
    pub exposure_within_invariant: bool,
    /// Exact order in which non-`Terminate` jobs were drained (smallest residue first).
    pub drain_order: Vec<JobId>,
    pub continued_without_rollback: usize,
    pub continued_after_rollback: usize,
    pub max_rollback_age_ms: u64,
    /// Total jobs stopped with a durable snapshot (both clean zero-rollback and rollback stops).
    pub stopped_with_snapshot: usize,
    /// Subset of `stopped_with_snapshot` that fell back to an earlier committed pass.
    pub stopped_with_rollback_snapshot: usize,
    pub terminated_by_policy: usize,
    pub lost: usize,
    pub total_bytes_uploaded: u64,
    pub elapsed_ms: u64,
    pub outcomes: Vec<JobDrainOutcome>,
}

impl DrainReport {
    /// Total jobs processed by this drain/recovery operation.
    pub fn total_jobs(&self) -> usize {
        self.continued_without_rollback
            + self.continued_after_rollback
            + self.stopped_with_snapshot
            + self.terminated_by_policy
            + self.lost
    }

    /// Completeness invariant: zero jobs lost and every outcome accounted for.
    pub fn is_complete(&self) -> bool {
        self.lost == 0 && self.total_jobs() == self.outcomes.len()
    }

    /// Strict notice-drain target (`spot.md` M5 Demo 6): zero rollbacks (resumed or stopped) and zero losses.
    pub fn zero_rollback_and_loss(&self) -> bool {
        self.continued_after_rollback == 0
            && self.stopped_with_rollback_snapshot == 0
            && self.lost == 0
            && self.max_rollback_age_ms == 0
    }

    fn suppressed_duplicate(worker_id: WorkerId, trigger: DrainTriggerKind) -> Self {
        Self {
            worker_id,
            trigger,
            cordoned: true,
            duplicate_suppressed: true,
            flushed_exits: 0,
            exposure_bytes_excluding_terminate: 0,
            exposure_within_invariant: true,
            drain_order: Vec::new(),
            continued_without_rollback: 0,
            continued_after_rollback: 0,
            max_rollback_age_ms: 0,
            stopped_with_snapshot: 0,
            stopped_with_rollback_snapshot: 0,
            terminated_by_policy: 0,
            lost: 0,
            total_bytes_uploaded: 0,
            elapsed_ms: 0,
            outcomes: Vec::new(),
        }
    }
}

/// Execution backend invoked by [`DrainOrchestrator`] for membership cordons, snapshots, and resumes.
pub trait DrainBackend {
    /// Cordon `worker_id` until `drain_until_unix_ms` and flush its exit outbox.
    fn cordon_and_flush(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_unix_ms: u64,
    ) -> Result<CordonAck, AutoscalerError>;

    /// Cordon new spawns and tighten the worker's periodic pass interval on a rebalance signal.
    fn apply_rebalance_cordon(
        &mut self,
        worker_id: WorkerId,
        new_pass_interval_ms: u64,
    ) -> Result<(), AutoscalerError>;

    /// Deliver a guest-visible `maintenance` notice to `job_id`.
    fn notify_maintenance(
        &mut self,
        worker_id: WorkerId,
        job_id: JobId,
        notice: &MaintenanceNotice,
    ) -> Result<(), AutoscalerError>;

    /// Stop-snapshot `job` on `source_worker` and upload its dirty residue before `cutoff_unix_ms`.
    fn stop_and_upload_snapshot(
        &mut self,
        source_worker: WorkerId,
        job: &HostedJob,
        cutoff_unix_ms: u64,
        now_unix_ms: u64,
    ) -> Result<SnapshotUploadOutcome, AutoscalerError>;

    /// Commit placement at `new_epoch` and resume `job` from durable `manifest` on `target_worker`.
    fn commit_and_resume(
        &mut self,
        job: &HostedJob,
        target_worker: WorkerId,
        new_epoch: PlacementEpoch,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError>;

    /// Record `job` cleanly stopped with durable `manifest` (no spare compute required).
    fn record_stopped_with_snapshot(
        &mut self,
        job: &HostedJob,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError>;

    /// Terminate `job` cleanly on `source_worker` (`PreemptionOutcome::Terminate`).
    fn terminate_job(
        &mut self,
        source_worker: WorkerId,
        job: &HostedJob,
    ) -> Result<(), AutoscalerError>;
}

/// Capacity demand driving on-demand preemption of spot-tier jobs (`spot.md`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PreemptionDemand {
    pub needed_cpu_millis: u32,
    pub needed_memory_mib: u32,
    pub deadline_unix_ms: u64,
    pub now_unix_ms: u64,
}

/// Configuration for [`DrainOrchestrator`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DrainConfig {
    /// Reserve window subtracted from deadline `T` before falling back to last committed pass.
    pub reserve_ms: u64,
    /// Numerator of pass-interval tightening factor on rebalance recommendation (default `1`).
    pub rebalance_tighten_num: u64,
    /// Denominator of pass-interval tightening factor on rebalance recommendation (default `2`).
    pub rebalance_tighten_den: u64,
    /// Lower bound on tightened pass interval in milliseconds.
    pub min_rebalance_pass_interval_ms: u64,
    /// Allow landing on a newer warden build during an emergency notice drain (`false` by default per `spot.md`).
    pub allow_newer_build_during_notice: bool,
}

impl Default for DrainConfig {
    fn default() -> Self {
        Self {
            reserve_ms: DEFAULT_DRAIN_RESERVE_MS,
            rebalance_tighten_num: 1,
            rebalance_tighten_den: 2,
            min_rebalance_pass_interval_ms: DEFAULT_MIN_REBALANCE_PASS_INTERVAL_MS,
            allow_newer_build_during_notice: false,
        }
    }
}

/// Orchestrates rebalance cordons, notice-driven spot drains, on-demand preemptions,
/// and no-notice hard-kill recoveries with per-`(worker_id, lease_term)` idempotency.
#[derive(Clone, Debug)]
pub struct DrainOrchestrator {
    config: DrainConfig,
    next_event_id: u64,
    worker_states: BTreeMap<(WorkerId, LeaseTerm), WorkerDrainLifecycle>,
}

impl Default for DrainOrchestrator {
    fn default() -> Self {
        Self::new(DrainConfig::default())
    }
}

impl DrainOrchestrator {
    pub fn new(config: DrainConfig) -> Self {
        Self {
            config,
            next_event_id: 1,
            worker_states: BTreeMap::new(),
        }
    }

    pub fn config(&self) -> &DrainConfig {
        &self.config
    }

    /// Return the tracked lifecycle state for `(worker_id, lease_term)`, if any.
    pub fn worker_lifecycle(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Option<WorkerDrainLifecycle> {
        self.worker_states.get(&(worker_id, lease_term)).copied()
    }

    fn is_terminal_session(&self, worker_id: WorkerId, lease_term: LeaseTerm) -> bool {
        matches!(
            self.worker_states.get(&(worker_id, lease_term)),
            Some(WorkerDrainLifecycle::Drained | WorkerDrainLifecycle::Recovered)
        )
    }

    /// Handle an AWS early rebalance recommendation (`spot.md`):
    /// cordons new spawns and tightens the pass interval without killing or draining active jobs.
    ///
    /// Strictly idempotent per `(worker_id, lease_term)` (B2).
    pub fn handle_rebalance<B: DrainBackend>(
        &mut self,
        source: &SourceWorkerState,
        backend: &mut B,
    ) -> Result<RebalanceOutcome, AutoscalerError> {
        let key = (source.worker_id, source.lease_term);
        match self.worker_states.get(&key).copied() {
            Some(WorkerDrainLifecycle::RebalanceCordoned {
                tightened_pass_interval_ms,
            }) => {
                return Ok(RebalanceOutcome {
                    worker_id: source.worker_id,
                    cordoned: true,
                    previous_pass_interval_ms: source.pass_interval_ms,
                    tightened_pass_interval_ms,
                    drained_jobs: 0,
                    duplicate_suppressed: true,
                });
            }
            Some(WorkerDrainLifecycle::Drained | WorkerDrainLifecycle::Recovered) => {
                return Ok(RebalanceOutcome {
                    worker_id: source.worker_id,
                    cordoned: true,
                    previous_pass_interval_ms: source.pass_interval_ms,
                    tightened_pass_interval_ms: source.pass_interval_ms,
                    drained_jobs: 0,
                    duplicate_suppressed: true,
                });
            }
            None => {}
        }

        let den = self.config.rebalance_tighten_den.max(1);
        let scaled = source
            .pass_interval_ms
            .saturating_mul(self.config.rebalance_tighten_num)
            / den;
        let tightened = scaled
            .max(self.config.min_rebalance_pass_interval_ms)
            .min(source.pass_interval_ms);
        backend.apply_rebalance_cordon(source.worker_id, tightened)?;
        self.worker_states.insert(
            key,
            WorkerDrainLifecycle::RebalanceCordoned {
                tightened_pass_interval_ms: tightened,
            },
        );
        Ok(RebalanceOutcome {
            worker_id: source.worker_id,
            cordoned: true,
            previous_pass_interval_ms: source.pass_interval_ms,
            tightened_pass_interval_ms: tightened,
            drained_jobs: 0,
            duplicate_suppressed: false,
        })
    }

    /// Drain all jobs off `source` in response to a reclaim notice, maintenance event, or scale-down.
    pub fn drain_with_notice<B: DrainBackend>(
        &mut self,
        source: &SourceWorkerState,
        targets: &[WorkerDrainTarget],
        trigger: DrainTrigger,
        now_unix_ms: u64,
        backend: &mut B,
    ) -> Result<DrainReport, AutoscalerError> {
        let mut working_targets = targets.to_vec();
        self.drain_with_notice_mut(source, &mut working_targets, trigger, now_unix_ms, backend)
    }

    /// Like [`Self::drain_with_notice`], mutating `targets` in place so capacity deductions and
    /// draining flags persist across concurrent multi-worker drains (M2).
    ///
    /// Strictly idempotent per `(worker_id, lease_term)` (B2).
    pub fn drain_with_notice_mut<B: DrainBackend>(
        &mut self,
        source: &SourceWorkerState,
        targets: &mut [WorkerDrainTarget],
        trigger: DrainTrigger,
        now_unix_ms: u64,
        backend: &mut B,
    ) -> Result<DrainReport, AutoscalerError> {
        let key = (source.worker_id, source.lease_term);
        if self.is_terminal_session(source.worker_id, source.lease_term) {
            return Ok(DrainReport::suppressed_duplicate(
                source.worker_id,
                trigger.kind(),
            ));
        }

        // Mark source draining in the shared target table immediately.
        for t in targets.iter_mut() {
            if t.worker_id == source.worker_id {
                t.draining = true;
            }
        }

        let deadline_unix_ms = trigger.deadline_unix_ms();
        let ack =
            backend.cordon_and_flush(source.worker_id, source.lease_term, deadline_unix_ms)?;
        if !ack.accepted {
            return Err(AutoscalerError::Drain(format!(
                "worker {} rejected drain cordon",
                format_worker_id(source.worker_id)
            )));
        }

        let report = self.execute_drain_batch(
            source,
            &source.jobs,
            targets,
            trigger.kind(),
            deadline_unix_ms,
            now_unix_ms,
            true,
            ack.flushed_exits,
            backend,
        )?;
        self.worker_states
            .insert(key, WorkerDrainLifecycle::Drained);
        Ok(report)
    }

    /// Preempt the minimum set of [`JobTier::Spot`] jobs on a non-reclaimable `source` needed
    /// to satisfy `demand` for incoming [`JobTier::OnDemand`] work.
    ///
    /// Uses the exact same drain mechanism as a cloud spot reclaim (`spot.md`: "One mechanism, two triggers"),
    /// rejects reclaimable source workers, verifies total spot capacity satisfies `demand` BEFORE
    /// evicting any jobs (M5), and never preempts [`JobTier::OnDemand`] jobs.
    pub fn preempt_spot_for_on_demand<B: DrainBackend>(
        &mut self,
        source: &SourceWorkerState,
        targets: &[WorkerDrainTarget],
        demand: PreemptionDemand,
        backend: &mut B,
    ) -> Result<DrainReport, AutoscalerError> {
        if source.reclaimable {
            return Err(AutoscalerError::Drain(format!(
                "worker {} is reclaimable and cannot host JobTier::OnDemand workloads",
                format_worker_id(source.worker_id)
            )));
        }

        // Select ONLY Spot jobs: Terminate first, then Stop, then smallest-residue Move.
        let mut spot_jobs: Vec<HostedJob> = source
            .jobs
            .iter()
            .filter(|j| j.tier.is_reclaimable())
            .cloned()
            .collect();
        spot_jobs.sort_by_key(|j| {
            let outcome_rank = match j.effective_outcome() {
                PreemptionOutcome::Terminate => 0u8,
                PreemptionOutcome::Stop => 1u8,
                PreemptionOutcome::Move => 2u8,
            };
            (outcome_rank, j.dirty_bytes, j.job_id)
        });

        let mut selected = Vec::new();
        let mut freed_cpu = 0u64;
        let mut freed_mem = 0u64;
        for job in spot_jobs {
            if freed_cpu >= u64::from(demand.needed_cpu_millis)
                && freed_mem >= u64::from(demand.needed_memory_mib)
            {
                break;
            }
            freed_cpu = freed_cpu.saturating_add(u64::from(job.cpu_millis));
            freed_mem = freed_mem.saturating_add(u64::from(job.memory_mib));
            selected.push(job);
        }

        // Verify selected spot jobs actually satisfy BOTH CPU and memory demand BEFORE evicting (M5).
        if freed_cpu < u64::from(demand.needed_cpu_millis)
            || freed_mem < u64::from(demand.needed_memory_mib)
        {
            return Err(AutoscalerError::Drain(format!(
                "worker {} lacks sufficient preemptible spot capacity: available ({freed_cpu} mCPU, {freed_mem} MiB) < needed ({} mCPU, {} MiB)",
                format_worker_id(source.worker_id),
                demand.needed_cpu_millis,
                demand.needed_memory_mib
            )));
        }

        let mut working_targets = targets.to_vec();
        self.execute_drain_batch(
            source,
            &selected,
            &mut working_targets,
            DrainTriggerKind::OnDemandPreemption,
            demand.deadline_unix_ms,
            demand.now_unix_ms,
            false,
            0,
            backend,
        )
    }

    /// Query `driver.confirm_terminated` and immediately recover a vanished worker without waiting
    /// for membership lease expiration (`spot.md`).
    ///
    /// Refuses recovery if the cloud provider has NOT affirmatively confirmed termination,
    /// protecting the "at most one instance" invariant, and suppresses duplicates for sessions
    /// already drained or recovered (B2).
    pub fn recover_on_cloud_confirmation<D: CloudDriver, B: DrainBackend>(
        &mut self,
        driver: &D,
        source: &SourceWorkerState,
        targets: &[WorkerDrainTarget],
        backend: &mut B,
    ) -> Result<DrainReport, AutoscalerError> {
        if self.is_terminal_session(source.worker_id, source.lease_term) {
            return Ok(DrainReport::suppressed_duplicate(
                source.worker_id,
                DrainTriggerKind::NoNoticeCloudConfirmed,
            ));
        }

        let Some(ref instance_id) = source.instance_id else {
            return Err(AutoscalerError::Drain(format!(
                "worker {} has no cloud instance_id for termination confirmation",
                format_worker_id(source.worker_id)
            )));
        };
        let conf = driver.confirm_terminated(instance_id)?;
        if !conf.confirmed_terminated {
            return Err(AutoscalerError::Drain(format!(
                "refusing no-notice recovery for worker {} ({}): cloud state is {:?} (not confirmed terminated)",
                format_worker_id(source.worker_id),
                instance_id.as_str(),
                conf.state
            )));
        }
        self.recover_without_notice(
            source,
            targets,
            HardLossTrigger::CloudConfirmedTermination {
                instance_id: instance_id.clone(),
                confirmed_at_unix_ms: conf.checked_at_unix_ms,
            },
            backend,
        )
    }

    /// Recover all `Spot` `Move` and `Stop` jobs from their last committed pass after a no-notice
    /// hard kill (confirmed by the cloud provider or by worker lease expiration).
    pub fn recover_without_notice<B: DrainBackend>(
        &mut self,
        source: &SourceWorkerState,
        targets: &[WorkerDrainTarget],
        trigger: HardLossTrigger,
        backend: &mut B,
    ) -> Result<DrainReport, AutoscalerError> {
        let mut working_targets = targets.to_vec();
        self.recover_without_notice_mut(source, &mut working_targets, trigger, backend)
    }

    /// Like [`Self::recover_without_notice`], mutating `targets` in place so capacity deductions
    /// persist across concurrent multi-worker recoveries (M2).
    ///
    /// Strictly idempotent per `(worker_id, lease_term)` (B2).
    pub fn recover_without_notice_mut<B: DrainBackend>(
        &mut self,
        source: &SourceWorkerState,
        targets: &mut [WorkerDrainTarget],
        trigger: HardLossTrigger,
        backend: &mut B,
    ) -> Result<DrainReport, AutoscalerError> {
        let (trigger_kind, recovery_ms) = match trigger {
            HardLossTrigger::CloudConfirmedTermination {
                confirmed_at_unix_ms,
                ..
            } => (
                DrainTriggerKind::NoNoticeCloudConfirmed,
                confirmed_at_unix_ms,
            ),
            HardLossTrigger::LeaseExpired { expired_at_unix_ms } => {
                (DrainTriggerKind::NoNoticeLeaseExpired, expired_at_unix_ms)
            }
        };

        let key = (source.worker_id, source.lease_term);
        if self.is_terminal_session(source.worker_id, source.lease_term) {
            return Ok(DrainReport::suppressed_duplicate(
                source.worker_id,
                trigger_kind,
            ));
        }

        // Mark vanished worker unavailable in shared target table.
        for t in targets.iter_mut() {
            if t.worker_id == source.worker_id {
                t.draining = true;
            }
        }

        let mut non_terminate: Vec<&HostedJob> = Vec::new();
        let mut terminate_jobs: Vec<&HostedJob> = Vec::new();
        for job in &source.jobs {
            if job.effective_outcome() == PreemptionOutcome::Terminate {
                terminate_jobs.push(job);
            } else {
                non_terminate.push(job);
            }
        }
        non_terminate.sort_by_key(|j| (j.dirty_bytes, j.job_id));

        let exposure_bytes: u64 = non_terminate
            .iter()
            .fold(0u64, |acc, j| acc.saturating_add(j.dirty_bytes));

        // Batch-place recoverable Move jobs preferring nearest locality (`VPC -> AZ -> region`).
        let recoverable_moves: Vec<&HostedJob> = non_terminate
            .iter()
            .copied()
            .filter(|j| j.tier.is_reclaimable() && j.last_committed_pass.is_some())
            .collect();
        let placements = batch_place_moves(
            source,
            &recoverable_moves,
            targets,
            self.config.allow_newer_build_during_notice,
        );

        let mut report = DrainReport {
            worker_id: source.worker_id,
            trigger: trigger_kind,
            cordoned: true,
            duplicate_suppressed: false,
            flushed_exits: 0,
            exposure_bytes_excluding_terminate: exposure_bytes,
            exposure_within_invariant: false,
            drain_order: non_terminate.iter().map(|j| j.job_id).collect(),
            continued_without_rollback: 0,
            continued_after_rollback: 0,
            max_rollback_age_ms: 0,
            stopped_with_snapshot: 0,
            stopped_with_rollback_snapshot: 0,
            terminated_by_policy: 0,
            lost: 0,
            total_bytes_uploaded: 0,
            elapsed_ms: 0,
            outcomes: Vec::with_capacity(source.jobs.len()),
        };

        for job in non_terminate {
            // `JobTier::OnDemand` never accepts silent rollback to a spot pass (Minor 3).
            if !job.tier.is_reclaimable() {
                report.lost += 1;
                report.outcomes.push(JobDrainOutcome {
                    job_id: job.job_id,
                    disposition: JobDrainDisposition::Lost,
                    dirty_bytes: job.dirty_bytes,
                    target_worker: None,
                    locality_tier: None,
                    manifest: None,
                    rollback_age_ms: 0,
                });
                continue;
            }

            match job.last_committed_pass {
                Some(pass) => {
                    let rollback_age_ms = recovery_ms.saturating_sub(pass.committed_at_unix_ms);
                    report.max_rollback_age_ms = report.max_rollback_age_ms.max(rollback_age_ms);
                    match job.effective_outcome() {
                        PreemptionOutcome::Move => {
                            if let Some(&(target_worker, loc_tier)) = placements.get(&job.job_id) {
                                let next_epoch = PlacementEpoch(job.epoch.0.saturating_add(1));
                                backend.commit_and_resume(
                                    job,
                                    target_worker,
                                    next_epoch,
                                    pass.manifest,
                                )?;
                                report.continued_after_rollback += 1;
                                report.outcomes.push(JobDrainOutcome {
                                    job_id: job.job_id,
                                    disposition: JobDrainDisposition::ContinuedAfterRollback,
                                    dirty_bytes: job.dirty_bytes,
                                    target_worker: Some(target_worker),
                                    locality_tier: Some(loc_tier),
                                    manifest: Some(pass.manifest),
                                    rollback_age_ms,
                                });
                            } else {
                                backend.record_stopped_with_snapshot(job, pass.manifest)?;
                                report.stopped_with_snapshot += 1;
                                report.stopped_with_rollback_snapshot += 1;
                                report.outcomes.push(JobDrainOutcome {
                                    job_id: job.job_id,
                                    disposition: JobDrainDisposition::StoppedWithRollbackSnapshot,
                                    dirty_bytes: job.dirty_bytes,
                                    target_worker: None,
                                    locality_tier: None,
                                    manifest: Some(pass.manifest),
                                    rollback_age_ms,
                                });
                            }
                        }
                        PreemptionOutcome::Stop => {
                            backend.record_stopped_with_snapshot(job, pass.manifest)?;
                            report.stopped_with_snapshot += 1;
                            report.stopped_with_rollback_snapshot += 1;
                            report.outcomes.push(JobDrainOutcome {
                                job_id: job.job_id,
                                disposition: JobDrainDisposition::StoppedWithRollbackSnapshot,
                                dirty_bytes: job.dirty_bytes,
                                target_worker: None,
                                locality_tier: None,
                                manifest: Some(pass.manifest),
                                rollback_age_ms,
                            });
                        }
                        PreemptionOutcome::Terminate => unreachable!(),
                    }
                }
                None => {
                    report.lost += 1;
                    report.outcomes.push(JobDrainOutcome {
                        job_id: job.job_id,
                        disposition: JobDrainDisposition::Lost,
                        dirty_bytes: job.dirty_bytes,
                        target_worker: None,
                        locality_tier: None,
                        manifest: None,
                        rollback_age_ms: 0,
                    });
                }
            }
        }

        for job in terminate_jobs {
            report.terminated_by_policy += 1;
            report.outcomes.push(JobDrainOutcome {
                job_id: job.job_id,
                disposition: JobDrainDisposition::TerminatedByPolicy,
                dirty_bytes: job.dirty_bytes,
                target_worker: None,
                locality_tier: None,
                manifest: None,
                rollback_age_ms: 0,
            });
        }

        // On a no-notice hard kill, notice_ms == 0; exposure is within the 0ms invariant only when
        // nothing was lost and zero unshipped residue bytes were discarded (Minor 2).
        report.exposure_within_invariant = report.lost == 0 && exposure_bytes == 0;
        self.worker_states
            .insert(key, WorkerDrainLifecycle::Recovered);
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_drain_batch<B: DrainBackend>(
        &mut self,
        source: &SourceWorkerState,
        jobs: &[HostedJob],
        targets: &mut [WorkerDrainTarget],
        trigger_kind: DrainTriggerKind,
        deadline_unix_ms: u64,
        now_unix_ms: u64,
        cordoned: bool,
        flushed_exits: u32,
        backend: &mut B,
    ) -> Result<DrainReport, AutoscalerError> {
        let mut non_terminate: Vec<&HostedJob> = Vec::new();
        let mut terminate_jobs: Vec<&HostedJob> = Vec::new();
        for job in jobs {
            if job.effective_outcome() == PreemptionOutcome::Terminate {
                terminate_jobs.push(job);
            } else {
                non_terminate.push(job);
            }
        }

        // Strict smallest-residue-first ordering (`spot.md`).
        non_terminate.sort_by_key(|j| (j.dirty_bytes, j.job_id));

        // Exposure accounting excludes `Terminate` jobs (`spot.md`).
        let exposure_bytes: u64 = non_terminate
            .iter()
            .fold(0u64, |acc, j| acc.saturating_add(j.dirty_bytes));
        let notice_window_ms = deadline_unix_ms.saturating_sub(now_unix_ms);
        let budget = ExposureBudget {
            dirty_bytes: exposure_bytes,
            drain_rate_bytes_per_sec: source.drain_rate_bytes_per_sec,
            notice_ms: notice_window_ms,
            reserve_ms: self.config.reserve_ms,
        };

        // Emit guest `maintenance` attribute lines before freezing.
        let event_id = self.next_event_id;
        self.next_event_id = self.next_event_id.saturating_add(1);
        for job in jobs {
            let kind = match job.effective_outcome() {
                PreemptionOutcome::Move => MaintenanceKind::Migrate,
                PreemptionOutcome::Stop => MaintenanceKind::Pause,
                PreemptionOutcome::Terminate => MaintenanceKind::Terminate,
            };
            let notice = MaintenanceNotice {
                event_id,
                kind,
                deadline_unix_ms,
            };
            backend.notify_maintenance(source.worker_id, job.job_id, &notice)?;
        }

        // Batch-place all `Move` jobs as one move batch, mutating shared target capacity (M2).
        let placements = batch_place_moves(
            source,
            &non_terminate,
            targets,
            self.config.allow_newer_build_during_notice,
        );

        let cutoff_ms = deadline_unix_ms.saturating_sub(self.config.reserve_ms);
        let mut current_time_ms = now_unix_ms;
        let mut worker_vanished = false;

        let mut report = DrainReport {
            worker_id: source.worker_id,
            trigger: trigger_kind,
            cordoned,
            duplicate_suppressed: false,
            flushed_exits,
            exposure_bytes_excluding_terminate: exposure_bytes,
            exposure_within_invariant: budget.within_invariant(),
            drain_order: non_terminate.iter().map(|j| j.job_id).collect(),
            continued_without_rollback: 0,
            continued_after_rollback: 0,
            max_rollback_age_ms: 0,
            stopped_with_snapshot: 0,
            stopped_with_rollback_snapshot: 0,
            terminated_by_policy: 0,
            lost: 0,
            total_bytes_uploaded: 0,
            elapsed_ms: 0,
            outcomes: Vec::with_capacity(jobs.len()),
        };

        for job in non_terminate {
            let upload_result = if !worker_vanished && current_time_ms < cutoff_ms {
                backend.stop_and_upload_snapshot(
                    source.worker_id,
                    job,
                    cutoff_ms,
                    current_time_ms,
                )?
            } else {
                SnapshotUploadOutcome::DeadlineExceeded { elapsed_ms: 0 }
            };

            match upload_result {
                SnapshotUploadOutcome::Committed {
                    manifest,
                    duration_ms,
                    bytes_uploaded,
                } => {
                    current_time_ms = current_time_ms.saturating_add(duration_ms);
                    report.total_bytes_uploaded =
                        report.total_bytes_uploaded.saturating_add(bytes_uploaded);

                    match job.effective_outcome() {
                        PreemptionOutcome::Move => {
                            if let Some(&(target_worker, loc_tier)) = placements.get(&job.job_id) {
                                let next_epoch = PlacementEpoch(job.epoch.0.saturating_add(1));
                                backend.commit_and_resume(
                                    job,
                                    target_worker,
                                    next_epoch,
                                    manifest,
                                )?;
                                report.continued_without_rollback += 1;
                                report.outcomes.push(JobDrainOutcome {
                                    job_id: job.job_id,
                                    disposition: JobDrainDisposition::ContinuedWithoutRollback,
                                    dirty_bytes: job.dirty_bytes,
                                    target_worker: Some(target_worker),
                                    locality_tier: Some(loc_tier),
                                    manifest: Some(manifest),
                                    rollback_age_ms: 0,
                                });
                            } else {
                                // Zero spare compute is NOT a loss (`spot.md`): stopped cleanly with durable snapshot.
                                backend.record_stopped_with_snapshot(job, manifest)?;
                                report.stopped_with_snapshot += 1;
                                report.outcomes.push(JobDrainOutcome {
                                    job_id: job.job_id,
                                    disposition: JobDrainDisposition::StoppedWithSnapshot,
                                    dirty_bytes: job.dirty_bytes,
                                    target_worker: None,
                                    locality_tier: None,
                                    manifest: Some(manifest),
                                    rollback_age_ms: 0,
                                });
                            }
                        }
                        PreemptionOutcome::Stop => {
                            backend.record_stopped_with_snapshot(job, manifest)?;
                            report.stopped_with_snapshot += 1;
                            report.outcomes.push(JobDrainOutcome {
                                job_id: job.job_id,
                                disposition: JobDrainDisposition::StoppedWithSnapshot,
                                dirty_bytes: job.dirty_bytes,
                                target_worker: None,
                                locality_tier: None,
                                manifest: Some(manifest),
                                rollback_age_ms: 0,
                            });
                        }
                        PreemptionOutcome::Terminate => unreachable!(),
                    }
                }
                SnapshotUploadOutcome::DeadlineExceeded { elapsed_ms } => {
                    current_time_ms = current_time_ms.saturating_add(elapsed_ms);
                    apply_pass_fallback(job, &placements, current_time_ms, backend, &mut report)?;
                }
                SnapshotUploadOutcome::WorkerVanished { .. } => {
                    worker_vanished = true;
                    apply_pass_fallback(job, &placements, current_time_ms, backend, &mut report)?;
                }
            }
        }

        // End `Terminate` jobs cleanly.
        for job in terminate_jobs {
            if !worker_vanished {
                backend.terminate_job(source.worker_id, job)?;
            }
            report.terminated_by_policy += 1;
            report.outcomes.push(JobDrainOutcome {
                job_id: job.job_id,
                disposition: JobDrainDisposition::TerminatedByPolicy,
                dirty_bytes: job.dirty_bytes,
                target_worker: None,
                locality_tier: None,
                manifest: None,
                rollback_age_ms: 0,
            });
        }

        report.elapsed_ms = current_time_ms.saturating_sub(now_unix_ms);
        Ok(report)
    }
}

fn apply_pass_fallback<B: DrainBackend>(
    job: &HostedJob,
    placements: &BTreeMap<JobId, (WorkerId, LocalityTier)>,
    current_time_ms: u64,
    backend: &mut B,
    report: &mut DrainReport,
) -> Result<(), AutoscalerError> {
    // `spot.md`: On-demand jobs NEVER roll back through spot pass fallback (Minor 3).
    if !job.tier.is_reclaimable() {
        return Err(AutoscalerError::Drain(format!(
            "planned drain could not ship JobTier::OnDemand job {:?} before cutoff; refusing rollback",
            job.job_id
        )));
    }

    match job.last_committed_pass {
        Some(pass) => {
            let rollback_age_ms = current_time_ms.saturating_sub(pass.committed_at_unix_ms);
            report.max_rollback_age_ms = report.max_rollback_age_ms.max(rollback_age_ms);
            match job.effective_outcome() {
                PreemptionOutcome::Move => {
                    if let Some(&(target_worker, loc_tier)) = placements.get(&job.job_id) {
                        let next_epoch = PlacementEpoch(job.epoch.0.saturating_add(1));
                        backend.commit_and_resume(job, target_worker, next_epoch, pass.manifest)?;
                        report.continued_after_rollback += 1;
                        report.outcomes.push(JobDrainOutcome {
                            job_id: job.job_id,
                            disposition: JobDrainDisposition::ContinuedAfterRollback,
                            dirty_bytes: job.dirty_bytes,
                            target_worker: Some(target_worker),
                            locality_tier: Some(loc_tier),
                            manifest: Some(pass.manifest),
                            rollback_age_ms,
                        });
                    } else {
                        backend.record_stopped_with_snapshot(job, pass.manifest)?;
                        report.stopped_with_snapshot += 1;
                        report.stopped_with_rollback_snapshot += 1;
                        report.outcomes.push(JobDrainOutcome {
                            job_id: job.job_id,
                            disposition: JobDrainDisposition::StoppedWithRollbackSnapshot,
                            dirty_bytes: job.dirty_bytes,
                            target_worker: None,
                            locality_tier: None,
                            manifest: Some(pass.manifest),
                            rollback_age_ms,
                        });
                    }
                }
                PreemptionOutcome::Stop => {
                    backend.record_stopped_with_snapshot(job, pass.manifest)?;
                    report.stopped_with_snapshot += 1;
                    report.stopped_with_rollback_snapshot += 1;
                    report.outcomes.push(JobDrainOutcome {
                        job_id: job.job_id,
                        disposition: JobDrainDisposition::StoppedWithRollbackSnapshot,
                        dirty_bytes: job.dirty_bytes,
                        target_worker: None,
                        locality_tier: None,
                        manifest: Some(pass.manifest),
                        rollback_age_ms,
                    });
                }
                PreemptionOutcome::Terminate => {}
            }
        }
        None => {
            report.lost += 1;
            report.outcomes.push(JobDrainOutcome {
                job_id: job.job_id,
                disposition: JobDrainDisposition::Lost,
                dirty_bytes: job.dirty_bytes,
                target_worker: None,
                locality_tier: None,
                manifest: None,
                rollback_age_ms: 0,
            });
        }
    }
    Ok(())
}

/// Score tuple for ranking move-batch targets (higher compares better).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct MoveTargetScore {
    /// Nearest locality first: SameVpc (3) > SameAz (2) > SameRegion (1) > RemoteRegion (0).
    locality_closeness: u8,
    /// Secondary tie-break inside `SameVpc`: prefer same AZ (1) over cross-AZ (0) (M3).
    same_az: u8,
    /// For `Spot` jobs, prefer reclaimable targets (1) over on-demand spillover (0) within same locality (M4).
    tier_preference: u8,
    /// Spread across workers with fewer active jobs.
    inverse_active_jobs: u32,
    /// Prefer more free memory headroom.
    free_memory_mib: u32,
    /// Prefer more free CPU headroom.
    free_cpu_millis: u32,
    /// Deterministic tie-breaker favoring lowest `worker_id`.
    inverse_worker_id: u64,
}

fn is_hardware_compatible(job: &HostedJob, target: &WorkerDrainTarget) -> bool {
    if target.shape_class == job.shape_class {
        return true;
    }
    let Some(ref job_hw) = job.hardware else {
        return false;
    };
    match &target.hardware {
        Some(target_hw) => target_hw == job_hw && target_hw.matches_probe(&target.probe),
        None => job_hw.gpu.is_none() && job_hw.matches_probe(&target.probe),
    }
}

/// Place all `Move` jobs from `non_terminate` as a single batch, preferring `VPC -> AZ -> region`.
fn batch_place_moves(
    source: &SourceWorkerState,
    non_terminate: &[&HostedJob],
    targets: &mut [WorkerDrainTarget],
    allow_newer_build_during_notice: bool,
) -> BTreeMap<JobId, (WorkerId, LocalityTier)> {
    let mut placements = BTreeMap::new();

    for job in non_terminate {
        if job.effective_outcome() != PreemptionOutcome::Move {
            continue;
        }
        let mut best: Option<(MoveTargetScore, usize, LocalityTier)> = None;
        for (idx, target) in targets.iter().enumerate() {
            if target.worker_id == source.worker_id || target.draining || target.rebalance_cordoned
            {
                continue;
            }
            if check_host_guardrails(&target.probe).is_err() {
                continue;
            }
            // Non-bypassable job-tier filter: OnDemand jobs never land on reclaimable workers.
            if !job.tier.is_reclaimable() && target.probe.reclaimable {
                continue;
            }
            // Hardware compatibility (supports cross-pool Spot -> OnDemand spillover; M4).
            if !is_hardware_compatible(job, target) {
                continue;
            }
            if job.region_pinned && target.locality.region != source.locality.region {
                continue;
            }
            if !allow_newer_build_during_notice
                && !target.has_warden_build(&job.warden_build_digest)
            {
                continue;
            }
            if target.free_cpu_millis < job.cpu_millis || target.free_memory_mib < job.memory_mib {
                continue;
            }

            let tier = source.locality.tier_relative_to(&target.locality);
            let locality_closeness = match tier {
                LocalityTier::SameVpc => 3,
                LocalityTier::SameAz => 2,
                LocalityTier::SameRegion => 1,
                LocalityTier::RemoteRegion => 0,
            };
            let same_az = u8::from(source.locality.same_az_as(&target.locality));
            let tier_preference = match job.tier {
                JobTier::Spot | JobTier::Batch => u8::from(target.probe.reclaimable),
                JobTier::OnDemand => 0,
            };
            let score = MoveTargetScore {
                locality_closeness,
                same_az,
                tier_preference,
                inverse_active_jobs: u32::MAX - target.active_jobs,
                free_memory_mib: target.free_memory_mib,
                free_cpu_millis: target.free_cpu_millis,
                inverse_worker_id: u64::MAX - target.worker_id,
            };
            if best.is_none_or(|(best_score, _, _)| score > best_score) {
                best = Some((score, idx, tier));
            }
        }

        if let Some((_, idx, loc_tier)) = best {
            let chosen = &mut targets[idx];
            chosen.free_cpu_millis = chosen.free_cpu_millis.saturating_sub(job.cpu_millis);
            chosen.free_memory_mib = chosen.free_memory_mib.saturating_sub(job.memory_mib);
            chosen.active_jobs = chosen.active_jobs.saturating_add(1);
            placements.insert(job.job_id, (chosen.worker_id, loc_tier));
        }
    }

    placements
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposure_budget_and_maintenance_line_formatting() {
        let budget = ExposureBudget {
            dirty_bytes: 500 * 1024 * 1024,
            drain_rate_bytes_per_sec: 100 * 1024 * 1024,
            notice_ms: 120_000,
            reserve_ms: 10_000,
        };
        assert_eq!(budget.max_exposure_bytes(), 11_000 * 1024 * 1024);
        assert!(budget.within_invariant());
        assert_eq!(budget.estimated_upload_ms(500 * 1024 * 1024), 5_000);

        let notice = MaintenanceNotice {
            event_id: 42,
            kind: MaintenanceKind::Migrate,
            deadline_unix_ms: 200_000,
        };
        assert_eq!(notice.format_line(80_000), "42 migrate 120000");
    }

    fn sample_job(
        runtime: JobRuntime,
        tier: JobTier,
        preemption_outcome: PreemptionOutcome,
        checkpointable: bool,
    ) -> HostedJob {
        HostedJob {
            job_id: JobId::new(0, 1),
            tenant_id: 1,
            shape_class: 1,
            hardware: None,
            runtime,
            tier,
            preemption_outcome,
            epoch: PlacementEpoch(1),
            cpu_millis: 1000,
            memory_mib: 512,
            dirty_bytes: 0,
            checkpointable,
            warden_build_digest: [0u8; 32],
            last_committed_pass: None,
            pass_interval_ms: 10_000,
            region_pinned: false,
        }
    }

    #[test]
    fn bare_and_vivid_runtimes_always_terminate_regardless_of_tier() {
        for runtime in [JobRuntime::Bare, JobRuntime::Vivid] {
            for tier in [JobTier::OnDemand, JobTier::Spot, JobTier::Batch] {
                for outcome in [
                    PreemptionOutcome::Move,
                    PreemptionOutcome::Stop,
                    PreemptionOutcome::Terminate,
                ] {
                    for checkpointable in [true, false] {
                        let job = sample_job(runtime, tier, outcome, checkpointable);
                        assert_eq!(
                            job.effective_outcome(),
                            PreemptionOutcome::Terminate,
                            "{runtime:?} job with tier={tier:?} outcome={outcome:?} must always terminate"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rvisor_runtime_effective_outcome_by_tier_and_checkpointability() {
        // OnDemand always takes Move under Rvisor.
        for outcome in [
            PreemptionOutcome::Move,
            PreemptionOutcome::Stop,
            PreemptionOutcome::Terminate,
        ] {
            for checkpointable in [true, false] {
                let job = sample_job(
                    JobRuntime::Rvisor,
                    JobTier::OnDemand,
                    outcome,
                    checkpointable,
                );
                assert_eq!(job.effective_outcome(), PreemptionOutcome::Move);
            }
        }

        // Spot and Batch honor preemption_outcome when checkpointable, else Terminate.
        for tier in [JobTier::Spot, JobTier::Batch] {
            for outcome in [
                PreemptionOutcome::Move,
                PreemptionOutcome::Stop,
                PreemptionOutcome::Terminate,
            ] {
                let cp = sample_job(JobRuntime::Rvisor, tier, outcome, true);
                assert_eq!(cp.effective_outcome(), outcome);

                let non_cp = sample_job(JobRuntime::Rvisor, tier, outcome, false);
                assert_eq!(non_cp.effective_outcome(), PreemptionOutcome::Terminate);
            }
        }
    }
}
