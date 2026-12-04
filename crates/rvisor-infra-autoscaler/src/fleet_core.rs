//! Sans-I/O regional fleet autoscaler core, per-region singleton active-passive lease guard,
//! startup cloud-side state reconciliation, and quotas-first / demand-type launch planning
//! (architecture issue #687, Sections 2, 3, and 5).

use std::collections::BTreeMap;
use std::fmt;

use rvisor_protocol::{HostArch, JobTier};

use crate::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, FleetLaunchRequest,
    InsufficientCapacityError, MachineCatalogEntry, ProviderInstanceState,
};
use crate::state_machine::{DrainReason, NodeBinaryVersion, TransitionError, WorkerLifecycleState};

/// Active-passive regional singleton lease token presented on every mutating autoscaler tick.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LeaseToken {
    /// Identifier of the autoscaler replica holding the lease.
    pub owner_id: String,
    /// Region scoped by this singleton lease.
    pub region: String,
    /// Monotonically increasing fencing token preventing split-brain during failovers / deploys.
    pub fencing_token: u64,
    /// Unix millisecond timestamp at which this lease expires (exclusive: `now >= expires_at` is expired).
    pub expires_at_unix_ms: u64,
}

/// Per-region singleton active-passive lease guard tracking the highest observed fencing token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SingletonLeaseState {
    expected_region: String,
    highest_fencing_token: u64,
    active_owner_id: Option<String>,
    last_validated_at_unix_ms: Option<u64>,
}

impl SingletonLeaseState {
    /// Create a new lease guard bound to `region`.
    pub fn new(region: impl Into<String>) -> Self {
        Self {
            expected_region: region.into(),
            highest_fencing_token: 0,
            active_owner_id: None,
            last_validated_at_unix_ms: None,
        }
    }

    /// Region bound to this lease guard.
    pub fn expected_region(&self) -> &str {
        self.expected_region.as_str()
    }

    /// Highest fencing token observed so far.
    pub fn highest_fencing_token(&self) -> u64 {
        self.highest_fencing_token
    }

    /// Owner ID that most recently held the lease.
    pub fn active_owner_id(&self) -> Option<&str> {
        self.active_owner_id.as_deref()
    }

    /// Advance the fencing floor when a newer leader (e.g. rolling deploy standby) is observed.
    pub fn observe_higher_fencing_token(&mut self, fencing_token: u64) {
        if fencing_token > self.highest_fencing_token {
            self.highest_fencing_token = fencing_token;
            self.active_owner_id = None;
        }
    }

    /// Validate that `token` matches this region, is not fenced, and is not expired at `now_unix_ms`.
    pub fn validate(
        &mut self,
        token: &LeaseToken,
        now_unix_ms: u64,
    ) -> Result<(), AutoscalerFleetError> {
        if token.region != self.expected_region {
            return Err(AutoscalerFleetError::LeaseRegionMismatch {
                expected: self.expected_region.clone(),
                actual: token.region.clone(),
            });
        }
        if token.fencing_token == 0 || token.fencing_token < self.highest_fencing_token {
            return Err(AutoscalerFleetError::LeaseFenced {
                token: token.fencing_token,
                highest_observed: self.highest_fencing_token,
            });
        }
        if token.fencing_token == self.highest_fencing_token
            && let Some(active_owner) = &self.active_owner_id
            && active_owner != &token.owner_id
        {
            return Err(AutoscalerFleetError::LeaseFenced {
                token: token.fencing_token,
                highest_observed: self.highest_fencing_token,
            });
        }
        if now_unix_ms >= token.expires_at_unix_ms {
            return Err(AutoscalerFleetError::LeaseExpired {
                expires_at_unix_ms: token.expires_at_unix_ms,
                now_unix_ms,
            });
        }
        self.highest_fencing_token = token.fencing_token;
        self.active_owner_id = Some(token.owner_id.clone());
        self.last_validated_at_unix_ms = Some(now_unix_ms);
        Ok(())
    }
}

/// Errors produced by [`AutoscalerCore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AutoscalerFleetError {
    /// Lease token has expired at the current clock timestamp.
    LeaseExpired {
        expires_at_unix_ms: u64,
        now_unix_ms: u64,
    },
    /// Lease token has a stale or conflicting fencing token.
    LeaseFenced { token: u64, highest_observed: u64 },
    /// Lease token is scoped to a different region than this autoscaler core.
    LeaseRegionMismatch { expected: String, actual: String },
    /// Underlying [`CloudDriver`] returned an error.
    Cloud(CloudError),
    /// Lifecycle state machine rejected an illegal transition.
    InvalidTransition(TransitionError),
    /// Referenced worker / instance ID is not tracked by the autoscaler core.
    UnknownWorker(String),
}

impl fmt::Display for AutoscalerFleetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LeaseExpired {
                expires_at_unix_ms,
                now_unix_ms,
            } => write!(
                f,
                "singleton autoscaler lease expired at {expires_at_unix_ms}ms (now {now_unix_ms}ms)"
            ),
            Self::LeaseFenced {
                token,
                highest_observed,
            } => {
                if token < highest_observed {
                    write!(
                        f,
                        "singleton autoscaler lease fenced: stale token {token} < highest observed {highest_observed}"
                    )
                } else if *token == 0 {
                    write!(
                        f,
                        "singleton autoscaler lease fenced: invalid zero token (highest observed {highest_observed})"
                    )
                } else {
                    write!(
                        f,
                        "singleton autoscaler lease fenced: conflicting owner for token {token} (highest observed {highest_observed})"
                    )
                }
            }
            Self::LeaseRegionMismatch { expected, actual } => {
                write!(
                    f,
                    "singleton lease region mismatch: expected `{expected}`, got `{actual}`"
                )
            }
            Self::Cloud(err) => write!(f, "cloud driver error: {err}"),
            Self::InvalidTransition(err) => write!(f, "invalid lifecycle transition: {err}"),
            Self::UnknownWorker(id) => write!(f, "unknown worker instance `{id}`"),
        }
    }
}

impl std::error::Error for AutoscalerFleetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cloud(err) => Some(err),
            Self::InvalidTransition(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CloudError> for AutoscalerFleetError {
    fn from(err: CloudError) -> Self {
        Self::Cloud(err)
    }
}

impl From<TransitionError> for AutoscalerFleetError {
    fn from(err: TransitionError) -> Self {
        Self::InvalidTransition(err)
    }
}

/// Configuration for [`AutoscalerCore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutoscalerCoreConfig {
    /// Target headroom above passive demand in basis points (`2000` = 20% headroom).
    pub headroom_bps: u32,
    /// Minimum duration (ms) an `Active` worker must remain at 0 jobs before scale-down.
    pub idle_scale_down_cooldown_ms: u64,
    /// Drain deadline window (ms) granted when initiating [`DrainReason::IdleScaleDown`].
    pub idle_drain_timeout_ms: u64,
    /// Maximum number of idle workers transitioned to `Draining` in a single tick.
    pub max_scale_down_per_tick: u32,
    /// Minimum number of `Active` workers retained in the region regardless of idle cooldown.
    pub min_active_workers: u32,
    /// Whether `Spot` / `Batch` demand may fall back to `OnDemand` when `Spot` quota or capacity
    /// is exhausted (respecting `OnDemand` quota first).
    pub allow_spot_to_on_demand_fallback: bool,
}

impl Default for AutoscalerCoreConfig {
    fn default() -> Self {
        Self {
            headroom_bps: 2_000,
            idle_scale_down_cooldown_ms: 300_000,
            idle_drain_timeout_ms: 60_000,
            max_scale_down_per_tick: 4,
            min_active_workers: 0,
            allow_spot_to_on_demand_fallback: false,
        }
    }
}

/// Resource demand aggregated for a `(tier, arch, gpu_kind)` slice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DemandBucket {
    pub tier: JobTier,
    pub arch: HostArch,
    pub gpu_kind: Option<String>,
    pub job_count: u32,
    pub cpu_millis: u64,
    pub ram_mib: u64,
    pub disk_mib: u64,
    pub gpu_count: u32,
}

impl DemandBucket {
    /// Construct a CPU-only demand bucket.
    pub fn cpu(
        tier: JobTier,
        arch: HostArch,
        job_count: u32,
        cpu_millis: u64,
        ram_mib: u64,
        disk_mib: u64,
    ) -> Self {
        Self {
            tier,
            arch,
            gpu_kind: None,
            job_count,
            cpu_millis,
            ram_mib,
            disk_mib,
            gpu_count: 0,
        }
    }

    /// Construct a GPU demand bucket.
    #[allow(clippy::too_many_arguments)]
    pub fn gpu(
        tier: JobTier,
        arch: HostArch,
        gpu_kind: impl Into<String>,
        job_count: u32,
        cpu_millis: u64,
        ram_mib: u64,
        disk_mib: u64,
        gpu_count: u32,
    ) -> Self {
        Self {
            tier,
            arch,
            gpu_kind: Some(gpu_kind.into()),
            job_count,
            cpu_millis,
            ram_mib,
            disk_mib,
            gpu_count,
        }
    }
}

/// Twofold regional demand feed consumed by [`AutoscalerCore::step`] (#687 Section 3).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FleetDemandSnapshot {
    /// Passive demand: live placed/running jobs + requested resources.
    pub passive: Vec<DemandBucket>,
    /// Active waiting demand: unplaceable pending jobs requiring immediate scale-up.
    pub pending_waiting: Vec<DemandBucket>,
}

/// Per-instance tracked worker record maintained by [`AutoscalerCore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackedWorker {
    pub instance_id: String,
    pub worker_id: Option<String>,
    pub machine_type: String,
    pub capacity_type: CapacityType,
    pub region: String,
    pub availability_zone: String,
    pub lifecycle: WorkerLifecycleState,
    pub binary_version: NodeBinaryVersion,
    pub launched_at_unix_ms: u64,
    pub idle_since_unix_ms: Option<u64>,
    pub active_jobs: u32,
    pub used_cpu_millis: u64,
    pub used_ram_mib: u64,
    pub used_disk_mib: u64,
    pub used_gpus: u32,
}

impl TrackedWorker {
    fn from_cloud_instance(instance: &CloudInstance, lifecycle: WorkerLifecycleState) -> Self {
        Self {
            instance_id: instance.instance_id.clone(),
            worker_id: instance.worker_id.clone(),
            machine_type: instance.machine_type.clone(),
            capacity_type: instance.capacity_type,
            region: instance.region.clone(),
            availability_zone: instance.availability_zone.clone(),
            lifecycle,
            binary_version: NodeBinaryVersion::new(0),
            launched_at_unix_ms: instance.launched_at_unix_ms,
            idle_since_unix_ms: None,
            active_jobs: 0,
            used_cpu_millis: 0,
            used_ram_mib: 0,
            used_disk_mib: 0,
            used_gpus: 0,
        }
    }
}

/// Summary of startup cloud-side state reconciliation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StartupReconciliationReport {
    /// Unknown cloud instances adopted into tracked fleet state (prevents double-launch).
    pub adopted_instances: Vec<String>,
    /// Tracked `Terminating` instances confirmed `Terminated` in cloud.
    pub transitioned_to_terminated: Vec<String>,
    /// Tracked non-terminal instances missing or unexpectedly terminated in cloud -> `Lost`.
    pub transitioned_to_lost: Vec<String>,
    /// Ops-cordoned workers preserved untouched during reconciliation.
    pub preserved_cordoned: Vec<String>,
}

/// Record of a worker drain initiated during a tick.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DrainStarted {
    pub instance_id: String,
    pub reason: DrainReason,
    pub deadline_unix_ms: u64,
}

/// Unmet capacity shortfall caused by cloud quota exhaustion or capacity shortage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuotaShortfall {
    pub arch: HostArch,
    pub gpu_kind: Option<String>,
    pub demand_reclaimable: bool,
    pub desired_instances: u32,
    pub launched_instances: u32,
    pub reason: String,
}

/// Structured, deterministic report emitted by every [`AutoscalerCore::step`] call.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AutoscalerTickReport {
    pub tick_seq: u64,
    pub now_unix_ms: u64,
    pub fencing_token: u64,
    pub launched: Vec<CloudInstance>,
    pub insufficient_capacity: Vec<InsufficientCapacityError>,
    pub drains_started: Vec<DrainStarted>,
    pub drained_workers: Vec<String>,
    pub terminations_requested: Vec<String>,
    pub terminations_confirmed: Vec<String>,
    pub quota_capped_shortfalls: Vec<QuotaShortfall>,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct ResourceTotals {
    cpu_millis: u64,
    ram_mib: u64,
    disk_mib: u64,
    gpus: u64,
}

impl ResourceTotals {
    fn add_bucket(&mut self, b: &DemandBucket) {
        self.cpu_millis = self.cpu_millis.saturating_add(b.cpu_millis);
        self.ram_mib = self.ram_mib.saturating_add(b.ram_mib);
        self.disk_mib = self.disk_mib.saturating_add(b.disk_mib);
        self.gpus = self.gpus.saturating_add(u64::from(b.gpu_count));
    }

    fn add_catalog_entry(&mut self, e: &MachineCatalogEntry) {
        self.cpu_millis = self.cpu_millis.saturating_add(u64::from(e.cpu_millis()));
        self.ram_mib = self.ram_mib.saturating_add(e.memory_mib());
        self.disk_mib = self.disk_mib.saturating_add(e.disk_mib());
        self.gpus = self.gpus.saturating_add(u64::from(e.gpu_count()));
    }

    fn with_headroom_bps(self, headroom_bps: u32) -> Self {
        let scale = |v: u64| -> u64 {
            let bonus = u128::from(v)
                .saturating_mul(u128::from(headroom_bps))
                .div_ceil(10_000);
            v.saturating_add(u64::try_from(bonus).unwrap_or(u64::MAX))
        };
        Self {
            cpu_millis: scale(self.cpu_millis),
            ram_mib: scale(self.ram_mib),
            disk_mib: scale(self.disk_mib),
            gpus: scale(self.gpus),
        }
    }

    fn add(self, other: Self) -> Self {
        Self {
            cpu_millis: self.cpu_millis.saturating_add(other.cpu_millis),
            ram_mib: self.ram_mib.saturating_add(other.ram_mib),
            disk_mib: self.disk_mib.saturating_add(other.disk_mib),
            gpus: self.gpus.saturating_add(other.gpus),
        }
    }

    fn saturating_sub(self, other: Self) -> Self {
        Self {
            cpu_millis: self.cpu_millis.saturating_sub(other.cpu_millis),
            ram_mib: self.ram_mib.saturating_sub(other.ram_mib),
            disk_mib: self.disk_mib.saturating_sub(other.disk_mib),
            gpus: self.gpus.saturating_sub(other.gpus),
        }
    }

    fn is_zero(self) -> bool {
        self.cpu_millis == 0 && self.ram_mib == 0 && self.disk_mib == 0 && self.gpus == 0
    }

    fn covers(self, required: Self) -> bool {
        self.cpu_millis >= required.cpu_millis
            && self.ram_mib >= required.ram_mib
            && self.disk_mib >= required.disk_mib
            && self.gpus >= required.gpus
    }

    fn instances_needed_for(self, entry: &MachineCatalogEntry) -> u32 {
        let mut needed: u64 = 0;
        if self.cpu_millis > 0 && entry.cpu_millis() > 0 {
            needed = needed.max(self.cpu_millis.div_ceil(u64::from(entry.cpu_millis())));
        }
        if self.ram_mib > 0 && entry.memory_mib() > 0 {
            needed = needed.max(self.ram_mib.div_ceil(entry.memory_mib()));
        }
        if self.disk_mib > 0 && entry.disk_mib() > 0 {
            needed = needed.max(self.disk_mib.div_ceil(entry.disk_mib()));
        }
        if self.gpus > 0 && entry.gpu_count() > 0 {
            needed = needed.max(self.gpus.div_ceil(u64::from(entry.gpu_count())));
        }
        u32::try_from(needed).unwrap_or(u32::MAX)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResourceGroupKey {
    arch: HostArch,
    gpu_kind: Option<String>,
}

impl ResourceGroupKey {
    const fn arch_rank(arch: HostArch) -> u8 {
        match arch {
            HostArch::Arm64 => 1,
            HostArch::X86_64 => 2,
        }
    }
}

impl Ord for ResourceGroupKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        Self::arch_rank(self.arch)
            .cmp(&Self::arch_rank(other.arch))
            .then_with(|| self.gpu_kind.cmp(&other.gpu_kind))
    }
}

impl PartialOrd for ResourceGroupKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Sans-I/O regional fleet autoscaler core.
///
/// Production control loops and deterministic DES backtesters drive the exact same compiled
/// `AutoscalerCore<D, C>` by injecting a [`CloudDriver`] and [`Clock`].
pub struct AutoscalerCore<D: CloudDriver, C: Clock> {
    driver: D,
    clock: C,
    config: AutoscalerCoreConfig,
    lease_state: SingletonLeaseState,
    workers: BTreeMap<String, TrackedWorker>,
    tick_seq: u64,
}

impl<D: CloudDriver, C: Clock> AutoscalerCore<D, C> {
    /// Construct a new [`AutoscalerCore`] for the region owned by `driver`.
    pub fn new(driver: D, clock: C, config: AutoscalerCoreConfig) -> Self {
        let region = driver.region().to_owned();
        Self {
            driver,
            clock,
            config,
            lease_state: SingletonLeaseState::new(region),
            workers: BTreeMap::new(),
            tick_seq: 0,
        }
    }

    /// Construct an [`AutoscalerCore`] seeded with previously persisted worker state (e.g.
    /// restored from a snapshot or WAL before running [`Self::reconcile_startup`]).
    pub fn with_initial_workers(
        driver: D,
        clock: C,
        config: AutoscalerCoreConfig,
        initial_workers: Vec<TrackedWorker>,
    ) -> Self {
        let mut core = Self::new(driver, clock, config);
        for worker in initial_workers {
            core.workers.insert(worker.instance_id.clone(), worker);
        }
        core
    }

    /// Borrow the underlying cloud driver.
    pub fn driver(&self) -> &D {
        &self.driver
    }

    /// Borrow the injectable clock.
    pub fn clock(&self) -> &C {
        &self.clock
    }

    /// Borrow the autoscaler configuration.
    pub fn config(&self) -> &AutoscalerCoreConfig {
        &self.config
    }

    /// Borrow the singleton lease guard state.
    pub fn lease_state(&self) -> &SingletonLeaseState {
        &self.lease_state
    }

    /// Mutable access to the singleton lease guard (e.g. to advance fencing floor on failover).
    pub fn lease_state_mut(&mut self) -> &mut SingletonLeaseState {
        &mut self.lease_state
    }

    /// Read-only view of all tracked workers keyed deterministically by `instance_id`.
    pub fn workers(&self) -> &BTreeMap<String, TrackedWorker> {
        &self.workers
    }

    /// Look up a single tracked worker by `instance_id`.
    pub fn worker(&self, instance_id: &str) -> Option<&TrackedWorker> {
        self.workers.get(instance_id)
    }

    /// Explicitly transition a tracked worker through [`WorkerLifecycleState::try_transition`].
    pub fn transition_worker(
        &mut self,
        instance_id: &str,
        next: WorkerLifecycleState,
    ) -> Result<WorkerLifecycleState, AutoscalerFleetError> {
        let worker = self
            .workers
            .get_mut(instance_id)
            .ok_or_else(|| AutoscalerFleetError::UnknownWorker(instance_id.to_owned()))?;
        let updated = worker.lifecycle.try_transition(next)?;
        worker.lifecycle = updated;
        if updated == WorkerLifecycleState::Active && worker.active_jobs == 0 {
            worker
                .idle_since_unix_ms
                .get_or_insert_with(|| self.clock.now_unix_ms());
        } else if updated != WorkerLifecycleState::Active {
            worker.idle_since_unix_ms = None;
        }
        Ok(updated)
    }

    /// Ops-cordon a worker (`Active` or `Upgrading` -> `Cordoned`).
    ///
    /// A cordoned worker accepts no new placements, leaves existing jobs undisturbed, and is
    /// **never** auto-terminated by the autoscaler.
    pub fn cordon_worker(
        &mut self,
        instance_id: &str,
    ) -> Result<WorkerLifecycleState, AutoscalerFleetError> {
        self.transition_worker(instance_id, WorkerLifecycleState::Cordoned)
    }

    /// Ops-uncordon a worker (`Cordoned` -> `Active`).
    pub fn uncordon_worker(
        &mut self,
        instance_id: &str,
    ) -> Result<WorkerLifecycleState, AutoscalerFleetError> {
        self.transition_worker(instance_id, WorkerLifecycleState::Active)
    }

    /// Update live workload telemetry for a tracked worker and maintain its idle timer.
    pub fn update_worker_load(
        &mut self,
        instance_id: &str,
        active_jobs: u32,
        used_cpu_millis: u64,
        used_ram_mib: u64,
        used_disk_mib: u64,
        used_gpus: u32,
    ) -> Result<(), AutoscalerFleetError> {
        let now_unix_ms = self.clock.now_unix_ms();
        let worker = self
            .workers
            .get_mut(instance_id)
            .ok_or_else(|| AutoscalerFleetError::UnknownWorker(instance_id.to_owned()))?;
        worker.active_jobs = active_jobs;
        worker.used_cpu_millis = used_cpu_millis;
        worker.used_ram_mib = used_ram_mib;
        worker.used_disk_mib = used_disk_mib;
        worker.used_gpus = used_gpus;
        if active_jobs == 0 && worker.lifecycle == WorkerLifecycleState::Active {
            worker.idle_since_unix_ms.get_or_insert(now_unix_ms);
        } else {
            worker.idle_since_unix_ms = None;
        }
        Ok(())
    }

    /// Ingest a cloud spot interruption notice, transitioning the worker cleanly to
    /// `Draining { reason: DrainReason::SpotInterruption, deadline_unix_ms }`.
    pub fn on_spot_interruption_notice(
        &mut self,
        instance_id: &str,
        deadline_unix_ms: u64,
    ) -> Result<WorkerLifecycleState, AutoscalerFleetError> {
        self.transition_worker(
            instance_id,
            WorkerLifecycleState::Draining {
                reason: DrainReason::SpotInterruption,
                deadline_unix_ms,
            },
        )
    }

    /// Reconcile cloud-side instance inventory against local tracked worker state at startup
    /// (or after a leader failover).
    ///
    /// Requires a valid, non-expired, non-fenced [`LeaseToken`].
    pub fn reconcile_startup(
        &mut self,
        lease: &LeaseToken,
    ) -> Result<StartupReconciliationReport, AutoscalerFleetError> {
        let now_ms = self.clock.now_unix_ms();
        self.lease_state.validate(lease, now_ms)?;

        let cloud_instances = self.driver.list_instances()?;
        let mut cloud_by_id: BTreeMap<String, CloudInstance> = BTreeMap::new();
        for inst in cloud_instances {
            cloud_by_id.insert(inst.instance_id.clone(), inst);
        }

        let mut report = StartupReconciliationReport::default();

        // 1. Reconcile already-tracked workers against cloud inventory.
        let tracked_ids: Vec<String> = self.workers.keys().cloned().collect();
        for id in tracked_ids {
            let Some(worker) = self.workers.get_mut(&id) else {
                continue;
            };
            if worker.lifecycle.is_terminal() {
                continue;
            }
            match cloud_by_id.get(&id) {
                Some(cloud_inst) => {
                    if cloud_inst.provider_state == ProviderInstanceState::Terminated {
                        if worker.lifecycle == WorkerLifecycleState::Terminating {
                            worker.lifecycle = worker
                                .lifecycle
                                .try_transition(WorkerLifecycleState::Terminated)?;
                            report.transitioned_to_terminated.push(id);
                        } else {
                            worker.lifecycle = worker
                                .lifecycle
                                .try_transition(WorkerLifecycleState::Lost)?;
                            report.transitioned_to_lost.push(id);
                        }
                    } else if worker.lifecycle.is_cordoned() {
                        // Crucial invariant: ops-cordoned workers are preserved untouched.
                        report.preserved_cordoned.push(id);
                    }
                }
                None => {
                    if worker.lifecycle == WorkerLifecycleState::Terminating {
                        worker.lifecycle = worker
                            .lifecycle
                            .try_transition(WorkerLifecycleState::Terminated)?;
                        report.transitioned_to_terminated.push(id);
                    } else {
                        worker.lifecycle = worker
                            .lifecycle
                            .try_transition(WorkerLifecycleState::Lost)?;
                        report.transitioned_to_lost.push(id);
                    }
                }
            }
        }

        // 2. Adopt unknown live cloud instances (and re-adopt reused/re-claimed instances
        //    whose previous local record reached a terminal state) so we never double-launch.
        for (id, cloud_inst) in cloud_by_id {
            let should_adopt = match self.workers.get(&id) {
                None => true,
                Some(worker) => {
                    worker.lifecycle.is_terminal()
                        && (cloud_inst.capacity_type == CapacityType::ReservedBareMetal
                            || cloud_inst.launched_at_unix_ms > worker.launched_at_unix_ms)
                }
            };
            if !should_adopt {
                continue;
            }
            let adopted_state = match cloud_inst.provider_state {
                ProviderInstanceState::Pending => Some(WorkerLifecycleState::Provisioning),
                ProviderInstanceState::Running => Some(WorkerLifecycleState::Joining),
                ProviderInstanceState::Stopping | ProviderInstanceState::Terminated => None,
            };
            if let Some(lifecycle) = adopted_state {
                let tracked = TrackedWorker::from_cloud_instance(&cloud_inst, lifecycle);
                self.workers.insert(id.clone(), tracked);
                report.adopted_instances.push(id);
            }
        }

        Ok(report)
    }

    /// Execute one deterministic autoscaler reconciliation tick.
    ///
    /// Validates `lease` FIRST; if the lease is expired, fenced, or for the wrong region,
    /// returns an error without issuing any `launch_fleet` or `terminate_instances` calls.
    pub fn step(
        &mut self,
        lease: &LeaseToken,
        demand: &FleetDemandSnapshot,
    ) -> Result<AutoscalerTickReport, AutoscalerFleetError> {
        let now_ms = self.clock.now_unix_ms();
        self.lease_state.validate(lease, now_ms)?;

        self.tick_seq = self.tick_seq.saturating_add(1);
        let mut report = AutoscalerTickReport {
            tick_seq: self.tick_seq,
            now_unix_ms: now_ms,
            fencing_token: lease.fencing_token,
            ..AutoscalerTickReport::default()
        };

        // Phase 1: Confirm any in-flight `Terminating` instances against cloud state.
        let has_terminating = self
            .workers
            .values()
            .any(|w| w.lifecycle == WorkerLifecycleState::Terminating);
        if has_terminating {
            let cloud_instances = self.driver.list_instances()?;
            let cloud_state: BTreeMap<String, ProviderInstanceState> = cloud_instances
                .into_iter()
                .map(|i| (i.instance_id, i.provider_state))
                .collect();
            let terminating_ids: Vec<String> = self
                .workers
                .values()
                .filter(|w| w.lifecycle == WorkerLifecycleState::Terminating)
                .map(|w| w.instance_id.clone())
                .collect();
            for id in terminating_ids {
                let is_gone = match cloud_state.get(&id) {
                    None => true,
                    Some(ProviderInstanceState::Terminated) => true,
                    Some(_) => false,
                };
                if is_gone && let Some(worker) = self.workers.get_mut(&id) {
                    worker.lifecycle = worker
                        .lifecycle
                        .try_transition(WorkerLifecycleState::Terminated)?;
                    report.terminations_confirmed.push(id);
                }
            }
        }

        // Phase 2: Advance `Draining` workers whose jobs finished or deadline elapsed -> `Drained`.
        let draining_ready: Vec<String> = self
            .workers
            .values()
            .filter_map(|w| match w.lifecycle {
                WorkerLifecycleState::Draining {
                    deadline_unix_ms, ..
                } if w.active_jobs == 0 || now_ms >= deadline_unix_ms => {
                    Some(w.instance_id.clone())
                }
                _ => None,
            })
            .collect();
        for id in draining_ready {
            if let Some(worker) = self.workers.get_mut(&id) {
                worker.lifecycle = worker
                    .lifecycle
                    .try_transition(WorkerLifecycleState::Drained)?;
                report.drained_workers.push(id);
            }
        }

        // Phase 3: Terminate `Drained` workers (never touches `Cordoned` workers).
        let to_terminate: Vec<String> = self
            .workers
            .values()
            .filter(|w| {
                w.lifecycle == WorkerLifecycleState::Drained
                    && w.lifecycle.allows_autoscaler_termination()
            })
            .map(|w| w.instance_id.clone())
            .collect();
        if !to_terminate.is_empty() {
            let accepted = self.driver.terminate_instances(&to_terminate)?;
            for id in accepted {
                if let Some(worker) = self.workers.get_mut(&id) {
                    worker.lifecycle = worker
                        .lifecycle
                        .try_transition(WorkerLifecycleState::Terminating)?;
                    report.terminations_requested.push(id);
                }
            }
        }

        // Phase 4: Aggregate twofold demand (passive + headroom, plus pending_waiting) per group.
        let catalog_by_type: BTreeMap<String, MachineCatalogEntry> = self
            .driver
            .catalog()
            .iter()
            .cloned()
            .map(|e| (e.machine_type().to_owned(), e))
            .collect();

        let mut passive_od: BTreeMap<ResourceGroupKey, ResourceTotals> = BTreeMap::new();
        let mut passive_reclaimable: BTreeMap<ResourceGroupKey, ResourceTotals> = BTreeMap::new();
        let mut pending_od: BTreeMap<ResourceGroupKey, ResourceTotals> = BTreeMap::new();
        let mut pending_reclaimable: BTreeMap<ResourceGroupKey, ResourceTotals> = BTreeMap::new();
        let mut all_groups: BTreeMap<ResourceGroupKey, ()> = BTreeMap::new();

        for bucket in &demand.passive {
            let key = ResourceGroupKey {
                arch: bucket.arch,
                gpu_kind: bucket.gpu_kind.clone(),
            };
            all_groups.insert(key.clone(), ());
            if bucket.tier.is_reclaimable() {
                passive_reclaimable
                    .entry(key)
                    .or_default()
                    .add_bucket(bucket);
            } else {
                passive_od.entry(key).or_default().add_bucket(bucket);
            }
        }
        for bucket in &demand.pending_waiting {
            let key = ResourceGroupKey {
                arch: bucket.arch,
                gpu_kind: bucket.gpu_kind.clone(),
            };
            all_groups.insert(key.clone(), ());
            if bucket.tier.is_reclaimable() {
                pending_reclaimable
                    .entry(key)
                    .or_default()
                    .add_bucket(bucket);
            } else {
                pending_od.entry(key).or_default().add_bucket(bucket);
            }
        }

        // Compute existing effective (non-cordoned, non-draining, non-terminal) capacity.
        let mut cap_non_reclaimable: BTreeMap<ResourceGroupKey, ResourceTotals> = BTreeMap::new();
        let mut cap_reclaimable: BTreeMap<ResourceGroupKey, ResourceTotals> = BTreeMap::new();
        for worker in self.workers.values() {
            if !matches!(
                worker.lifecycle,
                WorkerLifecycleState::Provisioning
                    | WorkerLifecycleState::Attesting
                    | WorkerLifecycleState::Joining
                    | WorkerLifecycleState::Active
                    | WorkerLifecycleState::Upgrading { .. }
            ) {
                continue;
            }
            if let Some(entry) = catalog_by_type.get(&worker.machine_type) {
                let key = ResourceGroupKey {
                    arch: entry.arch(),
                    gpu_kind: entry.gpu_kind().map(str::to_owned),
                };
                if worker.capacity_type.is_reclaimable() {
                    cap_reclaimable
                        .entry(key)
                        .or_default()
                        .add_catalog_entry(entry);
                } else {
                    cap_non_reclaimable
                        .entry(key)
                        .or_default()
                        .add_catalog_entry(entry);
                }
            }
        }

        // Phase 5: Quotas-first, then demand-type scale-up planning.
        let mut remaining_quota = self.driver.quotas()?;
        let is_bare_metal = self.driver.provider() == "bare-metal";
        let non_reclaimable_capacity_type = if is_bare_metal {
            CapacityType::ReservedBareMetal
        } else {
            CapacityType::OnDemand
        };

        let mut group_idx: usize = 0;
        // 5a. Satisfy non-reclaimable (OnDemand) demand FIRST (NEVER launches Spot!).
        for key in all_groups.keys() {
            let req_od = passive_od
                .get(key)
                .copied()
                .unwrap_or_default()
                .with_headroom_bps(self.config.headroom_bps)
                .add(pending_od.get(key).copied().unwrap_or_default());
            let have_od = cap_non_reclaimable.get(key).copied().unwrap_or_default();
            let shortfall = req_od.saturating_sub(have_od);
            if shortfall.is_zero() {
                continue;
            }
            group_idx = group_idx.saturating_add(1);
            let launched_entries = self.plan_and_launch_for_shortfall(
                lease.fencing_token,
                group_idx,
                key,
                shortfall,
                false,
                &[non_reclaimable_capacity_type],
                &mut remaining_quota,
                &catalog_by_type,
                &mut report,
            )?;
            for (cap_type, entry) in launched_entries {
                if cap_type.is_reclaimable() {
                    cap_reclaimable
                        .entry(key.clone())
                        .or_default()
                        .add_catalog_entry(&entry);
                } else {
                    cap_non_reclaimable
                        .entry(key.clone())
                        .or_default()
                        .add_catalog_entry(&entry);
                }
            }
        }

        // 5b. Satisfy reclaimable (Spot / Batch) demand: spare non-reclaimable capacity can absorb
        // reclaimable jobs too, then prefer Spot if Spot quota exists, optionally falling back to
        // OnDemand if configured and OnDemand quota allows.
        for key in all_groups.keys() {
            let req_od = passive_od
                .get(key)
                .copied()
                .unwrap_or_default()
                .with_headroom_bps(self.config.headroom_bps)
                .add(pending_od.get(key).copied().unwrap_or_default());
            let have_od = cap_non_reclaimable.get(key).copied().unwrap_or_default();
            let spare_od = have_od.saturating_sub(req_od);

            let req_rec = passive_reclaimable
                .get(key)
                .copied()
                .unwrap_or_default()
                .with_headroom_bps(self.config.headroom_bps)
                .add(pending_reclaimable.get(key).copied().unwrap_or_default());
            let have_rec = cap_reclaimable
                .get(key)
                .copied()
                .unwrap_or_default()
                .add(spare_od);
            let shortfall = req_rec.saturating_sub(have_rec);
            if shortfall.is_zero() {
                continue;
            }
            group_idx = group_idx.saturating_add(1);
            let capacity_order: Vec<CapacityType> = if is_bare_metal {
                vec![CapacityType::ReservedBareMetal]
            } else if self.config.allow_spot_to_on_demand_fallback {
                vec![CapacityType::Spot, CapacityType::OnDemand]
            } else {
                vec![CapacityType::Spot]
            };
            let launched_entries = self.plan_and_launch_for_shortfall(
                lease.fencing_token,
                group_idx,
                key,
                shortfall,
                true,
                &capacity_order,
                &mut remaining_quota,
                &catalog_by_type,
                &mut report,
            )?;
            for (cap_type, entry) in launched_entries {
                if cap_type.is_reclaimable() {
                    cap_reclaimable
                        .entry(key.clone())
                        .or_default()
                        .add_catalog_entry(&entry);
                } else {
                    cap_non_reclaimable
                        .entry(key.clone())
                        .or_default()
                        .add_catalog_entry(&entry);
                }
            }
        }

        // Phase 6: Scale-down idle `Active` workers (NEVER touches `Cordoned` workers).
        self.plan_idle_scale_down(
            now_ms,
            &catalog_by_type,
            &passive_od,
            &pending_od,
            &passive_reclaimable,
            &pending_reclaimable,
            &mut cap_non_reclaimable,
            &mut cap_reclaimable,
            &mut report,
        )?;

        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_and_launch_for_shortfall(
        &mut self,
        fencing_token: u64,
        group_idx: usize,
        key: &ResourceGroupKey,
        shortfall: ResourceTotals,
        demand_reclaimable: bool,
        capacity_order: &[CapacityType],
        remaining_quota: &mut crate::fleet_cloud::CloudQuota,
        catalog_by_type: &BTreeMap<String, MachineCatalogEntry>,
        report: &mut AutoscalerTickReport,
    ) -> Result<Vec<(CapacityType, MachineCatalogEntry)>, AutoscalerFleetError> {
        let mut matching: Vec<&MachineCatalogEntry> = self
            .driver
            .catalog()
            .iter()
            .filter(|e| {
                e.arch() == key.arch
                    && e.gpu_kind() == key.gpu_kind.as_deref()
                    && (shortfall.cpu_millis == 0 || e.cpu_millis() > 0)
                    && (shortfall.ram_mib == 0 || e.memory_mib() > 0)
                    && (shortfall.disk_mib == 0 || e.disk_mib() > 0)
                    && (shortfall.gpus == 0 || e.gpu_count() > 0)
            })
            .collect();

        // Deterministic candidate ranking: lowest hourly cost, then highest CPU perf, then name.
        matching.sort_by(|a, b| {
            a.hourly_cost_micros
                .cmp(&b.hourly_cost_micros)
                .then_with(|| b.cpu_perf_score().cmp(&a.cpu_perf_score()))
                .then_with(|| a.machine_type().cmp(b.machine_type()))
        });

        if matching.is_empty() {
            report.quota_capped_shortfalls.push(QuotaShortfall {
                arch: key.arch,
                gpu_kind: key.gpu_kind.clone(),
                demand_reclaimable,
                desired_instances: 1,
                launched_instances: 0,
                reason: "no matching machine types in catalog".to_owned(),
            });
            return Ok(Vec::new());
        }

        let mut remaining_shortfall = shortfall;
        let mut launched_entries = Vec::new();
        let mut total_launched: u32 = 0;

        // Evaluate each allowed capacity type in priority order, checking QUOTAS FIRST.
        for &cap_type in capacity_order {
            if remaining_shortfall.is_zero() {
                break;
            }
            let eligible: Vec<&MachineCatalogEntry> = matching
                .iter()
                .copied()
                .filter(|e| e.supports_capacity(cap_type))
                .collect();
            if eligible.is_empty() {
                continue;
            }

            // Filter to candidates that have remaining quota > 0 (quotas-first!).
            let quota_eligible: Vec<(&MachineCatalogEntry, u32)> = eligible
                .iter()
                .copied()
                .filter_map(|e| {
                    let cap = remaining_quota.max_launchable(e, cap_type);
                    if cap > 0 { Some((e, cap)) } else { None }
                })
                .collect();
            if quota_eligible.is_empty() {
                continue;
            }

            let primary = quota_eligible[0].0;
            let desired = remaining_shortfall.instances_needed_for(primary).max(1);
            // Strictly cap target_count by the maximum launchable across quota-eligible candidates.
            let max_quota_cap: u32 = quota_eligible.iter().map(|(_, c)| *c).max().unwrap_or(0);
            let target_count = desired.min(max_quota_cap);
            if target_count == 0 {
                continue;
            }

            let candidate_machine_types: Vec<String> = quota_eligible
                .iter()
                .map(|(e, _)| e.machine_type().to_owned())
                .collect();
            let req = FleetLaunchRequest {
                target_count,
                candidate_machine_types,
                capacity_type: cap_type,
                region: self.driver.region().to_owned(),
                idempotency_token: format!(
                    "tick-{}-f{}-g{}-{cap_type:?}",
                    self.tick_seq, fencing_token, group_idx
                ),
            };

            let result = self.driver.launch_fleet(&req)?;
            report
                .insufficient_capacity
                .extend(result.insufficient_capacity);

            for inst in result.launched {
                if let Some(entry) = catalog_by_type.get(&inst.machine_type) {
                    remaining_quota.consume(entry, inst.capacity_type, 1);
                    let added = ResourceTotals {
                        cpu_millis: u64::from(entry.cpu_millis()),
                        ram_mib: entry.memory_mib(),
                        disk_mib: entry.disk_mib(),
                        gpus: u64::from(entry.gpu_count()),
                    };
                    remaining_shortfall = remaining_shortfall.saturating_sub(added);
                    launched_entries.push((inst.capacity_type, entry.clone()));
                }
                let tracked =
                    TrackedWorker::from_cloud_instance(&inst, WorkerLifecycleState::Provisioning);
                self.workers.insert(inst.instance_id.clone(), tracked);
                report.launched.push(inst);
                total_launched = total_launched.saturating_add(1);
            }
        }

        if !remaining_shortfall.is_zero() {
            let still_needed = remaining_shortfall.instances_needed_for(matching[0]).max(1);
            report.quota_capped_shortfalls.push(QuotaShortfall {
                arch: key.arch,
                gpu_kind: key.gpu_kind.clone(),
                demand_reclaimable,
                desired_instances: total_launched.saturating_add(still_needed),
                launched_instances: total_launched,
                reason: "quota or cloud capacity exhausted".to_owned(),
            });
        }

        Ok(launched_entries)
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_idle_scale_down(
        &mut self,
        now_ms: u64,
        catalog_by_type: &BTreeMap<String, MachineCatalogEntry>,
        passive_od: &BTreeMap<ResourceGroupKey, ResourceTotals>,
        pending_od: &BTreeMap<ResourceGroupKey, ResourceTotals>,
        passive_reclaimable: &BTreeMap<ResourceGroupKey, ResourceTotals>,
        pending_reclaimable: &BTreeMap<ResourceGroupKey, ResourceTotals>,
        cap_non_reclaimable: &mut BTreeMap<ResourceGroupKey, ResourceTotals>,
        cap_reclaimable: &mut BTreeMap<ResourceGroupKey, ResourceTotals>,
        report: &mut AutoscalerTickReport,
    ) -> Result<(), AutoscalerFleetError> {
        if self.config.max_scale_down_per_tick == 0 {
            return Ok(());
        }

        let mut active_count: u32 = self
            .workers
            .values()
            .filter(|w| w.lifecycle == WorkerLifecycleState::Active)
            .count()
            .try_into()
            .unwrap_or(u32::MAX);

        if active_count <= self.config.min_active_workers {
            return Ok(());
        }

        // Collect idle `Active` candidates ONLY. `Cordoned` workers are strictly excluded.
        let mut candidates: Vec<(u64, String)> = self
            .workers
            .values()
            .filter(|w| {
                w.lifecycle == WorkerLifecycleState::Active
                    && w.lifecycle.allows_autoscaler_termination()
                    && w.active_jobs == 0
                    && w.idle_since_unix_ms.is_some_and(|since| {
                        now_ms >= since.saturating_add(self.config.idle_scale_down_cooldown_ms)
                    })
            })
            .map(|w| {
                (
                    w.idle_since_unix_ms.unwrap_or(now_ms),
                    w.instance_id.clone(),
                )
            })
            .collect();

        // Deterministic ordering: longest-idle first, tie-break by instance_id.
        candidates.sort();

        let mut scaled_down: u32 = 0;
        for (_, instance_id) in candidates {
            if scaled_down >= self.config.max_scale_down_per_tick
                || active_count <= self.config.min_active_workers
            {
                break;
            }
            let Some(worker) = self.workers.get(&instance_id) else {
                continue;
            };
            // Double-check invariant before mutating.
            if !worker.lifecycle.allows_autoscaler_termination() {
                continue;
            }
            let Some(entry) = catalog_by_type.get(&worker.machine_type) else {
                continue;
            };
            let key = ResourceGroupKey {
                arch: entry.arch(),
                gpu_kind: entry.gpu_kind().map(str::to_owned),
            };
            let entry_totals = ResourceTotals {
                cpu_millis: u64::from(entry.cpu_millis()),
                ram_mib: entry.memory_mib(),
                disk_mib: entry.disk_mib(),
                gpus: u64::from(entry.gpu_count()),
            };

            let req_od = passive_od
                .get(&key)
                .copied()
                .unwrap_or_default()
                .with_headroom_bps(self.config.headroom_bps)
                .add(pending_od.get(&key).copied().unwrap_or_default());
            let req_rec = passive_reclaimable
                .get(&key)
                .copied()
                .unwrap_or_default()
                .with_headroom_bps(self.config.headroom_bps)
                .add(pending_reclaimable.get(&key).copied().unwrap_or_default());

            let cur_od = cap_non_reclaimable.get(&key).copied().unwrap_or_default();
            let cur_rec = cap_reclaimable.get(&key).copied().unwrap_or_default();

            let (next_od, next_rec) = if worker.capacity_type.is_reclaimable() {
                (cur_od, cur_rec.saturating_sub(entry_totals))
            } else {
                (cur_od.saturating_sub(entry_totals), cur_rec)
            };

            let od_ok = next_od.covers(req_od);
            let rec_ok = next_rec.add(next_od.saturating_sub(req_od)).covers(req_rec);
            if !od_ok || !rec_ok {
                continue;
            }

            let deadline_unix_ms = now_ms.saturating_add(self.config.idle_drain_timeout_ms);
            if let Some(worker_mut) = self.workers.get_mut(&instance_id) {
                worker_mut.lifecycle =
                    worker_mut
                        .lifecycle
                        .try_transition(WorkerLifecycleState::Draining {
                            reason: DrainReason::IdleScaleDown,
                            deadline_unix_ms,
                        })?;
                worker_mut.idle_since_unix_ms = None;
            }
            cap_non_reclaimable.insert(key.clone(), next_od);
            cap_reclaimable.insert(key, next_rec);
            active_count = active_count.saturating_sub(1);
            scaled_down = scaled_down.saturating_add(1);
            report.drains_started.push(DrainStarted {
                instance_id,
                reason: DrainReason::IdleScaleDown,
                deadline_unix_ms,
            });
        }

        Ok(())
    }
}
