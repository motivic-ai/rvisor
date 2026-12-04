//! Core in-memory scheduler state, worker tracking, exclusions, and placement batch preparation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::Location;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::WorkerSummary;

use rvisor_protocol::{
    Attempt, CancelStatus, DrainResponse, ExitReason, ExitRecord, HostProbe, JobCreateRequest,
    JobId, JobKind, JobLimits, JobRuntime, JobTier, LeaderTerm, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, RequestId, ShapeClassId, ShardId, SpawnItem,
    TerminateResponse, WorkerId,
};

use crate::batch::{BatchBacklog, FleetRoom};
use crate::blackout::RegionBlackoutCoordinator;
use crate::bursting::{
    DEFAULT_DISK_MIB, EqPeakHoldEstimator, JobPlacementConstraints, MIN_RAM_MIB, MIN_VCPUS_MILLIS,
    WorkerCapacityLedger, WorkerHardwareProfile,
};
use crate::diagnostics::Diagnostics;
use crate::hook_chain::{BurstPlacementContext, HookChainHandle};
use crate::plugin::{BatchPlacementRequest, PluginHost};
use crate::reservations::ReservationTracker;
use crate::table::{WorkerLocality, WorkerTable};
use crate::wire::WorkerOutbound;

#[cfg(test)]
use super::SLOW_RENEWAL_PATH;
use super::config::{RefusalKind, SpawnBuildError, validate_create_request_for_placement};
use super::shared::compute_retry_backoff;
use super::{
    BATCH_FILL_BACKOFF, DEFAULT_ALL_EXCLUDED_TIMEOUT_MS, DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
    DEFAULT_EXCLUSION_MAX_BACKOFF_MS, MAX_PENDING_EXITS, MAX_REFUSED_JOBS_HISTORY,
    MAX_REMEMBERED_IDENTITIES, MAX_SPAWN_BATCH_ITEMS, build_spawn_item, unix_ms, unix_now_ms,
};

pub(super) struct SlotState<T> {
    pub(super) value: Option<T>,
    pub(super) disconnected: bool,
}

pub(super) struct ReplySlot<T> {
    pub(super) state: Mutex<SlotState<T>>,
    pub(super) cv: Condvar,
}

impl<T> ReplySlot<T> {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SlotState {
                value: None,
                disconnected: false,
            }),
            cv: Condvar::new(),
        })
    }

    pub(super) fn deliver(&self, value: T) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.value = Some(value);
        self.cv.notify_all();
    }

    pub(super) fn disconnect(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.disconnected = true;
        self.cv.notify_all();
    }

    pub(super) fn wait_until(&self, deadline: Instant, stop: &AtomicBool) -> Option<T> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(val) = guard.value.take() {
                return Some(val);
            }
            if guard.disconnected || stop.load(Ordering::Acquire) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            let (next, _) = self
                .cv
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }
}

pub(super) struct PendingCancel {
    pub(super) request_id: RequestId,
    pub(super) attempt: Attempt,
    pub(super) slot: Arc<ReplySlot<CancelStatus>>,
}

pub(super) type RpcWaiterKey = (WorkerId, LeaseTerm, u64);

pub(super) struct WorkerEntry {
    pub(super) worker_id: WorkerId,
    pub(super) identity: String,
    pub(super) listen_addr: String,
    pub(super) tunnel_addr: String,
    pub(super) probe: HostProbe,
    pub(super) shape_class: ShapeClassId,
    pub(super) locality: WorkerLocality,
    pub(super) lease_term: LeaseTerm,
    pub(super) lease_expires_at: Instant,
    pub(super) lease_reap_signaled: bool,
    pub(super) draining: bool,
    /// Per-connection wire frame sequence number of the latest accepted `LeaseRenewRequest`.
    /// A `TelemetryBatch` read from the wire before that sequence must not overwrite `draining`.
    pub(super) last_renew_frame_seq: u64,
    pub(super) outbound: Arc<WorkerOutbound>,
}

impl WorkerEntry {
    pub(super) fn to_summary(
        &self,
        table: &WorkerTable,
        reservations: &ReservationTracker,
    ) -> WorkerSummary {
        let (base_cpu, base_mem, base_active, draining) =
            if let Some(row) = table.row_by_id(self.worker_id) {
                (
                    row.free_cpu_millis,
                    row.free_memory_mib,
                    row.active_jobs,
                    row.is_draining(),
                )
            } else {
                (
                    self.probe.total_cpu_millis,
                    self.probe.total_memory_mib,
                    0,
                    self.draining,
                )
            };
        let (free_cpu, free_mem, active_jobs) =
            reservations.apply_to_capacity(self.worker_id, base_cpu, base_mem, base_active);
        WorkerSummary {
            worker_id: self.worker_id,
            identity: self.identity.clone(),
            listen_addr: self.listen_addr.clone(),
            tunnel_addr: self.tunnel_addr.clone(),
            arch: self.probe.arch,
            lease_term: self.lease_term,
            total_cpu_millis: self.probe.total_cpu_millis,
            free_cpu_millis: free_cpu,
            total_memory_mib: self.probe.total_memory_mib,
            free_memory_mib: free_mem,
            reclaimable: self.probe.reclaimable,
            draining,
            active_jobs,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum JobPhase {
    Pending,
    Placed,
}

#[derive(Clone, Debug)]
pub(super) struct ActivePlacement {
    pub(super) worker_id: WorkerId,
    pub(super) lease_term: LeaseTerm,
    pub(super) leader_term: LeaderTerm,
    pub(super) attempt: Attempt,
    pub(super) epoch: PlacementEpoch,
    pub(super) reserved: bool,
    pub(super) reservation_seq: Option<u64>,
    /// `true` while `append_placement` is in flight so `cancel_placement` waits
    /// until the commit finishes before deciding whether to cancel or re-place.
    pub(super) committing: bool,
    pub(super) admitted: bool,
    pub(super) ready: bool,
    pub(super) control_endpoint: Option<String>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum ExclusionKind {
    /// Transient capacity refusal (`NoCapacity`); cleared early when fresh telemetry
    /// reports sufficient free capacity for the job, or when `expires_at` elapses.
    NoCapacity,
    /// Permanent spec refusal (`InvalidSpec`); never cleared by capacity telemetry and never
    /// expires. Terminal once every live worker has refused with `InvalidSpec`.
    InvalidSpec,
    /// Other transient refusal (`Draining`, `StaleLeaseTerm`, `StaleLeaderTerm`,
    /// or `UnsupportedBuild`); expires after exponential backoff `expires_at`.
    Transient,
}

#[derive(Copy, Clone, Debug)]
pub(super) struct ExclusionEntry {
    pub(super) kind: ExclusionKind,
    /// `None` for permanent exclusions (`InvalidSpec`); `Some(instant)` for expiring exclusions.
    pub(super) expires_at: Option<Instant>,
    /// Number of consecutive exclusions recorded for this worker (for exponential backoff).
    pub(super) strikes: u32,
}

impl ExclusionEntry {
    pub(super) fn is_active(&self, now: Instant) -> bool {
        self.expires_at.is_none_or(|exp| now < exp)
    }
}

#[derive(Clone, Debug)]
pub(super) struct PendingExit {
    pub(super) record: ExitRecord,
    pub(super) ready_failure_message: Option<String>,
    pub(super) ready_reported: bool,
    pub(super) retry_after: Instant,
    pub(super) attempts: u32,
}

pub(super) struct TrackedJob {
    pub(super) create_log_index: u64,
    pub(super) request: JobCreateRequest,
    pub(super) next_attempt: u32,
    pub(super) next_epoch: PlacementEpoch,
    pub(super) excluded_workers: HashMap<WorkerId, ExclusionEntry>,
    /// When this job first observed every live worker actively excluded.
    pub(super) all_excluded_since: Option<Instant>,
    /// Most recent committed placement `(worker_id, attempt, epoch)` in the request log,
    /// retained while `Pending` after a refusal/cancel so an all-excluded timeout exit
    /// can target the log's current placement.
    pub(super) last_committed_placement: Option<(WorkerId, Attempt, PlacementEpoch)>,
    pub(super) phase: JobPhase,
    pub(super) queued: bool,
    /// `true` once a scheduler-initiated terminal exit is in flight or queued for retry.
    pub(super) exiting: bool,
    pub(super) retry_after: Option<Instant>,
    pub(super) consecutive_failures: u32,
    pub(super) active_placement: Option<ActivePlacement>,
    pub(super) batch_promote_at: Option<Instant>,
}

pub(super) struct DispatchItem {
    pub(super) job_id: JobId,
    pub(super) worker_id: WorkerId,
    pub(super) lease_term: LeaseTerm,
    pub(super) leader_term: LeaderTerm,
    pub(super) outbound: Arc<WorkerOutbound>,
    pub(super) placement_record: PlacementRecord,
    pub(super) spawn_item: SpawnItem,
}

pub(super) struct DisconnectedRpcs {
    pub(super) cancels: Vec<Arc<ReplySlot<CancelStatus>>>,
    pub(super) drains: Vec<Arc<ReplySlot<DrainResponse>>>,
    pub(super) terminates: Vec<Arc<ReplySlot<TerminateResponse>>>,
}

impl DisconnectedRpcs {
    pub(super) fn notify_all(self) {
        for slot in self.cancels {
            slot.disconnect();
        }
        for slot in self.drains {
            slot.disconnect();
        }
        for slot in self.terminates {
            slot.disconnect();
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
pub(super) enum PlacementEvent {
    Pass,
    WaitReturned((Instant, &'static Location<'static>), bool),
}

pub(super) struct SchedulerState {
    pub(super) diagnostics: Diagnostics,
    pub(super) leader_term: LeaderTerm,
    pub(super) shutdown: bool,
    pub(super) workers: HashMap<WorkerId, WorkerEntry>,
    /// Lease term of each worker's most recent session, kept after it ends.
    pub(super) latest_session: HashMap<WorkerId, LeaseTerm>,
    pub(super) worker_table: WorkerTable,
    pub(super) reservations: ReservationTracker,
    pub(super) placement_seed: u64,
    pub(super) identity_to_worker_id: HashMap<String, WorkerId>,
    pub(super) jobs: HashMap<JobId, TrackedJob>,
    pub(super) refused_jobs: HashMap<JobId, (u64, RefusalKind)>,
    pub(super) refused_job_order: VecDeque<JobId>,
    pub(super) pending_queue: VecDeque<JobId>,
    #[cfg(test)]
    pub(super) pause_dispatches: Option<mpsc::Receiver<()>>,
    #[cfg(test)]
    pub(super) placement_events: Option<mpsc::Sender<PlacementEvent>>,
    /// When and where this state was last locked, for a lease renewal that had to wait for it.
    pub(super) taken: (Instant, &'static Location<'static>),
    pub(super) batch_backlog: BatchBacklog,
    pub(super) batch_room_shards: u16,
    pub(super) batch_fill_after: Option<Instant>,
    pub(super) pending_cancels: HashMap<RpcWaiterKey, PendingCancel>,
    pub(super) pending_drains: HashMap<RpcWaiterKey, Arc<ReplySlot<DrainResponse>>>,
    pub(super) pending_terminates: HashMap<RpcWaiterKey, Arc<ReplySlot<TerminateResponse>>>,
    pub(super) session_leases: HashMap<(WorkerId, LeaseTerm), Instant>,
    pub(super) exclusion_initial_backoff_ms: u64,
    pub(super) exclusion_max_backoff_ms: u64,
    pub(super) all_excluded_timeout_ms: u64,
    pub(super) exits_in_flight: HashSet<JobId>,
    pub(super) pending_exits: HashMap<(JobId, PlacementEpoch), PendingExit>,
    pub(super) pending_exit_order: VecDeque<(JobId, PlacementEpoch)>,
    pub(super) local_region: Option<String>,
    pub(super) blackout_coordinator: Option<RegionBlackoutCoordinator>,
}

impl SchedulerState {
    pub(super) fn new(
        shard_id: ShardId,
        initial_leader_term: LeaderTerm,
        diagnostics: Diagnostics,
    ) -> Self {
        Self {
            diagnostics,
            leader_term: initial_leader_term,
            shutdown: false,
            workers: HashMap::new(),
            latest_session: HashMap::new(),
            worker_table: WorkerTable::new(),
            reservations: ReservationTracker::new(shard_id),
            placement_seed: 0,
            identity_to_worker_id: HashMap::new(),
            jobs: HashMap::new(),
            refused_jobs: HashMap::new(),
            refused_job_order: VecDeque::new(),
            pending_queue: VecDeque::new(),
            #[cfg(test)]
            pause_dispatches: None,
            #[cfg(test)]
            placement_events: None,
            taken: (Instant::now(), Location::caller()),
            batch_backlog: BatchBacklog::new(),
            batch_room_shards: 1,
            batch_fill_after: None,
            pending_cancels: HashMap::new(),
            pending_drains: HashMap::new(),
            pending_terminates: HashMap::new(),
            session_leases: HashMap::new(),
            exclusion_initial_backoff_ms: DEFAULT_EXCLUSION_INITIAL_BACKOFF_MS,
            exclusion_max_backoff_ms: DEFAULT_EXCLUSION_MAX_BACKOFF_MS,
            all_excluded_timeout_ms: DEFAULT_ALL_EXCLUDED_TIMEOUT_MS,
            exits_in_flight: HashSet::new(),
            pending_exits: HashMap::new(),
            pending_exit_order: VecDeque::new(),
            local_region: None,
            blackout_coordinator: None,
        }
    }

    /// Returns `true` when `job_id`'s target region is configured in
    /// [`Self::blackout_coordinator`] and currently cordoned (`Degraded`, `Blackout`, or
    /// `Recovering`).
    pub(super) fn is_job_region_cordoned(&self, job_id: JobId) -> bool {
        let Some(ref coord) = self.blackout_coordinator else {
            return false;
        };
        let region_id = if job_id.region_id() != 0 {
            Some(u16::from(job_id.region_id()))
        } else {
            self.local_region
                .as_deref()
                .and_then(|name| coord.region_id_by_name(name))
        };
        let Some(rid) = region_id else {
            return false;
        };
        coord.region_name(rid).is_some() && !coord.is_admitting_new_placements(rid)
    }

    fn build_hook_chain_context(&self, cand: &CandidateJob) -> BurstPlacementContext {
        let region_name = self
            .blackout_coordinator
            .as_ref()
            .and_then(|c| c.region_name(u16::from(cand.job_id.region_id())))
            .or(self.local_region.as_deref())
            .unwrap_or("default")
            .to_owned();

        let default_arch = self
            .workers
            .values()
            .next()
            .map_or(rvisor_protocol::HostArch::X86_64, |w| w.probe.arch);
        let cpu_req = cand.request.cpu_millis.max(MIN_VCPUS_MILLIS);
        let mem_req = u64::from(cand.request.memory_mib).max(MIN_RAM_MIB);
        let req_gpu_kind = (!cand.request.gpu_kind.as_str().is_empty())
            .then(|| cand.request.gpu_kind.as_str().to_owned());
        let constraints = JobPlacementConstraints {
            tier: cand.request.flags.tier().unwrap_or(JobTier::OnDemand),
            runtime: cand.request.runtime,
            vcpus_requested_millis: cpu_req,
            vcpus_limit_millis: cpu_req,
            ram_requested_mib: mem_req,
            ram_limit_mib: mem_req,
            disk_mib: DEFAULT_DISK_MIB,
            arch: default_arch,
            cpu_caps: 0,
            min_cpu_perf_score: 0.0,
            gpu_kind: req_gpu_kind.clone(),
            gpu_count: cand.request.gpu_count,
            gpu_exact_class: None,
            region: region_name.clone(),
            sensitive: false,
        };

        let mut ledgers = Vec::with_capacity(self.workers.len());
        for (&worker_id, entry) in &self.workers {
            if cand.batch_req.excluded_workers.contains(&worker_id) {
                continue;
            }
            let idx = self.worker_table.index_of(worker_id);
            let reserved = self.reservations.totals_for(worker_id);
            let free_cpu = idx
                .map_or(entry.probe.total_cpu_millis, |i| {
                    self.worker_table.free_cpu_millis[i]
                })
                .saturating_sub(reserved.cpu_millis);
            let free_mem = idx
                .map_or(entry.probe.total_memory_mib, |i| {
                    self.worker_table.free_memory_mib[i]
                })
                .saturating_sub(reserved.memory_mib);
            let free_gpus = idx.map_or(0, |i| {
                self.worker_table.free_gpus(i, cand.request.gpu_kind, &[])
            });
            let worker_gpu_kind = match (&req_gpu_kind, free_gpus > 0) {
                (Some(kind), true) => Some(kind.clone()),
                _ => entry.probe.gpu_classes.first().map(|c| c.model.clone()),
            };
            let row_draining = idx.is_some_and(|i| {
                (self.worker_table.region_flags[i] & crate::table::REGION_FLAG_DRAINING) != 0
            });
            let worker_region = self
                .blackout_coordinator
                .as_ref()
                .and_then(|c| c.region_name(entry.locality.region_id))
                .map(str::to_owned)
                .unwrap_or_else(|| region_name.clone());
            let profile = WorkerHardwareProfile {
                vivid: entry.probe.vivid,
                vivid_partial_restore: entry.probe.vivid_partial_restore,
                worker_id,
                arch: entry.probe.arch,
                cpu_caps: 0,
                cpu_perf_score: 1.0,
                gpu_kind: worker_gpu_kind,
                gpu_total: free_gpus,
                region: worker_region,
                reclaimable: entry.probe.reclaimable,
                draining: entry.draining || row_draining,
                sensitive_numa_isolated: false,
                allocatable_cpu_millis: free_cpu,
                allocatable_memory_mib: u64::from(free_mem),
                allocatable_disk_mib: DEFAULT_DISK_MIB * 4,
            };
            ledgers.push(WorkerCapacityLedger::new(profile));
        }

        BurstPlacementContext {
            job_id: cand.job_id,
            constraints,
            workers: ledgers,
            estimator: Arc::new(EqPeakHoldEstimator::default()),
            now_unix_ms: unix_now_ms(),
            rng_seed: self.placement_seed,
        }
    }

    /// Record a worker exclusion on `job_id` with exponential backoff for transient refusals
    /// or permanent exclusion for `InvalidSpec`.
    pub(super) fn exclude_worker_for_job(
        &mut self,
        job_id: JobId,
        worker_id: WorkerId,
        kind: ExclusionKind,
        now: Instant,
    ) {
        let initial_ms = self.exclusion_initial_backoff_ms;
        let max_ms = self.exclusion_max_backoff_ms;
        let all_live_excluded = {
            let Some(job) = self.jobs.get_mut(&job_id) else {
                return;
            };
            let prev = job.excluded_workers.get(&worker_id).copied();
            let entry = if kind == ExclusionKind::InvalidSpec
                || prev.is_some_and(|e| e.kind == ExclusionKind::InvalidSpec)
            {
                ExclusionEntry {
                    kind: ExclusionKind::InvalidSpec,
                    expires_at: None,
                    strikes: prev.map_or(1, |e| e.strikes.saturating_add(1)),
                }
            } else {
                let strikes = prev.map_or(1, |e| e.strikes.saturating_add(1));
                let shift = strikes.saturating_sub(1).min(10);
                let backoff_ms = initial_ms.saturating_mul(1u64 << shift).min(max_ms);
                ExclusionEntry {
                    kind,
                    expires_at: Some(now + Duration::from_millis(backoff_ms)),
                    strikes,
                }
            };
            job.excluded_workers.insert(worker_id, entry);
            !self.workers.is_empty()
                && self.workers.keys().all(|wid| {
                    job.excluded_workers
                        .get(wid)
                        .is_some_and(|e| e.is_active(now))
                })
        };
        if all_live_excluded && let Some(job) = self.jobs.get_mut(&job_id) {
            job.all_excluded_since.get_or_insert(now);
        }
    }

    /// Queue a scheduler-written exit for bounded retry on the log poller's cadence (`Issue #523`).
    pub(super) fn enqueue_pending_exit(
        &mut self,
        record: ExitRecord,
        ready_failure_message: Option<String>,
        ready_reported: bool,
        now: Instant,
    ) {
        let key = (record.job_id, record.epoch);
        let attempts = self
            .pending_exits
            .get(&key)
            .map_or(1, |e| e.attempts.saturating_add(1));
        let retry_after = now + compute_retry_backoff(attempts);
        let newly_inserted = self
            .pending_exits
            .insert(
                key,
                PendingExit {
                    record,
                    ready_failure_message,
                    ready_reported,
                    retry_after,
                    attempts,
                },
            )
            .is_none();
        if newly_inserted {
            self.pending_exit_order.push_back(key);
        }
        while self.pending_exits.len() > MAX_PENDING_EXITS {
            let Some(oldest) = self.pending_exit_order.pop_front() else {
                break;
            };
            self.pending_exits.remove(&oldest);
        }
    }

    pub(super) fn remove_pending_exit(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        self.pending_exits.remove(&(job_id, epoch));
        if self.pending_exit_order.len() > self.pending_exits.len().saturating_mul(2).max(64) {
            self.pending_exit_order
                .retain(|k| self.pending_exits.contains_key(k));
        }
    }

    pub(super) fn prune_superseded_pending_exits(
        &mut self,
        job_id: JobId,
        min_live_epoch: PlacementEpoch,
    ) {
        self.pending_exits
            .retain(|&(jid, ep), _| jid != job_id || ep >= min_live_epoch);
    }

    pub(super) fn earliest_pending_exit_retry(&self) -> Option<Instant> {
        self.pending_exits
            .values()
            .filter(|e| !self.exits_in_flight.contains(&e.record.job_id))
            .map(|e| e.retry_after)
            .min()
    }

    /// When the lease of session `(worker_id, lease_term)` ends; `None` once it has.
    pub(super) fn session_lease_expires_at(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Option<Instant> {
        self.session_leases.get(&(worker_id, lease_term)).copied()
    }

    pub(super) fn extend_session_lease(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        expires_at: Instant,
    ) {
        let entry = self
            .session_leases
            .entry((worker_id, lease_term))
            .or_insert(expires_at);
        *entry = (*entry).max(expires_at);
    }

    /// Record a permanently refused job in the bounded FIFO refusal history
    /// (separate from live `self.jobs`), returning `true` if this `(job_id, create_log_index)`
    /// was newly refused (and `false` if already recorded at `>= create_log_index`).
    pub(super) fn record_refused_job(
        &mut self,
        job_id: JobId,
        create_log_index: u64,
        reason: RefusalKind,
    ) -> bool {
        if let Some(&(prev_idx, _)) = self.refused_jobs.get(&job_id)
            && create_log_index <= prev_idx
        {
            return false;
        }
        self.jobs.remove(&job_id);
        let newly_inserted = self
            .refused_jobs
            .insert(job_id, (create_log_index, reason))
            .is_none();
        if newly_inserted {
            self.refused_job_order.push_back(job_id);
        }
        while self.refused_jobs.len() > MAX_REFUSED_JOBS_HISTORY {
            let Some(oldest) = self.refused_job_order.pop_front() else {
                break;
            };
            self.refused_jobs.remove(&oldest);
        }
        true
    }

    pub(super) fn worker_summary(&self, worker_id: WorkerId) -> Option<WorkerSummary> {
        self.workers
            .get(&worker_id)
            .map(|w| w.to_summary(&self.worker_table, &self.reservations))
    }

    pub(super) fn enqueue_pending_back(&mut self, job_id: JobId) {
        self.enqueue_pending(job_id, false);
    }

    pub(super) fn enqueue_pending_front(&mut self, job_id: JobId) {
        self.enqueue_pending(job_id, true);
    }

    pub(super) fn enqueue_pending(&mut self, job_id: JobId, front: bool) {
        let Some(job) = self.jobs.get_mut(&job_id) else {
            return;
        };
        if job.phase != JobPhase::Pending || job.queued || job.exiting {
            return;
        }
        job.queued = true;
        match job.batch_promote_at {
            Some(at) => {
                self.batch_backlog.insert(at, job_id);
            }
            None if front => self.pending_queue.push_front(job_id),
            None => self.pending_queue.push_back(job_id),
        }
    }

    pub(super) fn candidate(
        &self,
        job_id: JobId,
        job: &TrackedJob,
        now: Instant,
    ) -> Option<CandidateJob> {
        let mut excluded: Vec<WorkerId> = job
            .excluded_workers
            .iter()
            .filter_map(|(&wid, entry)| entry.is_active(now).then_some(wid))
            .collect();
        // A worker whose session predates `SpawnSource::Bare` cannot be sent one.
        if job.request.kind != JobKind::ImageBuild && job.request.runtime == JobRuntime::Bare {
            excluded.extend(
                self.workers
                    .values()
                    .filter(|w| w.outbound.protocol_version() < PROTOCOL_VERSION)
                    .map(|w| w.worker_id),
            );
        }
        CandidateJob::new(job_id, job, excluded)
    }

    pub(super) fn promote_due_batch_jobs(&mut self, now: Instant) {
        while let Some((at, job_id)) = self.batch_backlog.pop_due(now) {
            if let Some(job) = self.jobs.get_mut(&job_id)
                && job.phase == JobPhase::Pending
                && job.batch_promote_at == Some(at)
            {
                job.batch_promote_at = None;
                self.pending_queue.push_back(job_id);
            }
        }
    }

    pub(super) fn batch_fill_due(&self, now: Instant) -> bool {
        !self.batch_backlog.is_empty() && self.batch_fill_after.is_none_or(|at| now >= at)
    }

    /// One window of waiting batch jobs, cut to this shard's share of the fleet's room above
    /// [`crate::BATCH_FLEET_HEADROOM_PERCENT`].
    pub(super) fn batch_fill_candidates(
        &mut self,
        membership_shards: u16,
        now: Instant,
    ) -> Vec<CandidateJob> {
        let mut room = FleetRoom::measure(
            &self.worker_table,
            &self.reservations,
            self.batch_room_shards.max(membership_shards),
        );
        if room == FleetRoom::default() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (at, job_id) in self.batch_backlog.window(MAX_SPAWN_BATCH_ITEMS) {
            if self.exits_in_flight.contains(&job_id) || self.is_job_region_cordoned(job_id) {
                continue;
            }
            let Some(job) = self.jobs.get(&job_id) else {
                self.batch_backlog.remove(at, job_id);
                continue;
            };
            if job.phase != JobPhase::Pending || job.exiting || job.batch_promote_at != Some(at) {
                self.batch_backlog.remove(at, job_id);
                continue;
            }
            if job.retry_after.is_some_and(|r| now < r) {
                continue;
            }
            let Some(cand) = self.candidate(job_id, job, now) else {
                continue;
            };
            if room.take(job.request.cpu_millis, job.request.memory_mib) {
                out.push(cand);
            }
        }
        out
    }

    /// Release an unreflected shard reservation from `worker_id` regardless of whether
    /// the worker rejoined with a newer `LeaseTerm`.
    pub(super) fn release_active_reservation(
        &mut self,
        worker_id: WorkerId,
        reservation_seq: Option<u64>,
        job_id: JobId,
    ) -> Option<WorkerSummary> {
        let released = match reservation_seq {
            Some(seq) => self.reservations.release_by_seq(worker_id, seq),
            None => false,
        };
        if !released {
            let _ = self.reservations.release_by_job(worker_id, job_id);
        }
        self.worker_summary(worker_id)
    }

    pub(super) fn drain_rpcs_for_session(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> DisconnectedRpcs {
        let cancel_keys: Vec<RpcWaiterKey> = self
            .pending_cancels
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let cancels = cancel_keys
            .into_iter()
            .filter_map(|k| self.pending_cancels.remove(&k).map(|p| p.slot))
            .collect();

        let drain_keys: Vec<RpcWaiterKey> = self
            .pending_drains
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let drains = drain_keys
            .into_iter()
            .filter_map(|k| self.pending_drains.remove(&k))
            .collect();

        let term_keys: Vec<RpcWaiterKey> = self
            .pending_terminates
            .keys()
            .copied()
            .filter(|(wid, lt, _)| *wid == worker_id && *lt == lease_term)
            .collect();
        let terminates = term_keys
            .into_iter()
            .filter_map(|k| self.pending_terminates.remove(&k))
            .collect();

        DisconnectedRpcs {
            cancels,
            drains,
            terminates,
        }
    }

    pub(super) fn prune_inactive_identities_if_needed(&mut self) {
        if self.identity_to_worker_id.len() <= MAX_REMEMBERED_IDENTITIES {
            return;
        }
        let active_ids: HashSet<WorkerId> = self.workers.keys().copied().collect();
        self.identity_to_worker_id
            .retain(|_, wid| active_ids.contains(wid));
    }

    /// Walk `pending_queue` once in bounded Wasm batches (`<= MAX_SPAWN_BATCH_ITEMS`),
    /// run the active WebAssembly plugin (with Repo Rule 6 built-in stage validation &
    /// deterministic fallback), record watermarked shard reservations, and prepare dispatches.
    /// Batch jobs due at `now` join the queue first; when nothing else is left waiting, one
    /// window of waiting batch jobs is offered within the fleet's room.
    ///
    /// Returns `(dispatches, earliest_retry_after, timed_out_exits)`. Jobs waiting for workers or
    /// in backoff stay in `pending_queue` without head-of-line blocking later jobs.
    pub(super) fn prepare_dispatches(
        &mut self,
        plugin_host: &PluginHost,
        placement_hook_chain: Option<&HookChainHandle<BurstPlacementContext, Option<WorkerId>>>,
        hook_chain_evals: &AtomicU64,
        unsupported_kind_refusals: &AtomicU64,
        membership_shards: u16,
        now: Instant,
    ) -> (
        Vec<DispatchItem>,
        Option<Instant>,
        Vec<(ExitRecord, String)>,
    ) {
        #[cfg(test)]
        if let Some(events) = &self.placement_events {
            let _ = events.send(PlacementEvent::Pass);
        }
        #[cfg(test)]
        if let Some(pause) = self.pause_dispatches.take() {
            let _ = pause.recv_timeout(SLOW_RENEWAL_PATH);
        }
        self.promote_due_batch_jobs(now);
        let queue_len = self.pending_queue.len();
        if (queue_len == 0 && self.batch_backlog.is_empty()) || self.workers.is_empty() {
            return (Vec::new(), None, Vec::new());
        }

        let mut ready_jobs: Vec<CandidateJob> = Vec::with_capacity(queue_len);
        let mut earliest_retry: Option<Instant> = None;
        let mut timed_out_exits: Vec<(ExitRecord, String)> = Vec::new();
        let all_excluded_timeout = Duration::from_millis(self.all_excluded_timeout_ms);

        for _ in 0..queue_len {
            let Some(job_id) = self.pending_queue.pop_front() else {
                break;
            };
            if self.exits_in_flight.contains(&job_id) {
                self.pending_queue.push_back(job_id);
                continue;
            }
            let Some(job) = self
                .jobs
                .get(&job_id)
                .filter(|j| j.phase == JobPhase::Pending && !j.exiting)
            else {
                if let Some(j) = self.jobs.get_mut(&job_id) {
                    j.queued = false;
                }
                continue;
            };
            let (req_validation, retry_after) = (
                validate_create_request_for_placement(&job.request),
                job.retry_after,
            );

            // Defense-in-depth exhaustive JobKind + create-request check before batch placement.
            if let Err(err) = req_validation {
                let create_log_index = self.jobs.remove(&job_id).map_or(0, |j| j.create_log_index);
                let refusal = RefusalKind::from_spawn_error(err);
                if self.record_refused_job(job_id, create_log_index, refusal) {
                    let count = if matches!(err, SpawnBuildError::UnsupportedJobKind(_)) {
                        unsupported_kind_refusals
                            .fetch_add(1, Ordering::Relaxed)
                            .saturating_add(1)
                    } else {
                        unsupported_kind_refusals.load(Ordering::Relaxed)
                    };
                    self.diagnostics.send(format!(
                        "rvisor-infra-scheduler: refusing job {} in placement queue: {err} (total_unsupported_kind_refusals={count})",
                        job_id
                    ));
                }
                continue;
            }

            // Check expiring worker exclusions and bounded all-workers-excluded wait (`Issue #521`).
            let has_unexcluded_worker = self
                .workers
                .keys()
                .any(|wid| !job.excluded_workers.contains_key(wid));
            let all_live_excluded = self.workers.keys().all(|wid| {
                job.excluded_workers
                    .get(wid)
                    .is_some_and(|e| e.is_active(now))
            });
            let earliest_excl_expiry = self
                .workers
                .keys()
                .filter_map(|wid| job.excluded_workers.get(wid))
                .filter_map(|e| e.expires_at.filter(|&exp| now < exp))
                .min();

            let timed_out_exit = {
                let job = self.jobs.get_mut(&job_id).expect("checked above");
                if has_unexcluded_worker {
                    job.all_excluded_since = None;
                } else if all_live_excluded {
                    job.all_excluded_since.get_or_insert(now);
                }
                if let Some(since) = job.all_excluded_since {
                    let deadline = since + all_excluded_timeout;
                    if now >= deadline {
                        if let Some((wid, attempt, epoch)) = job.last_committed_placement {
                            job.exiting = true;
                            job.queued = false;
                            Some((
                                ExitRecord {
                                    record_version: RECORD_VERSION,
                                    job_id,
                                    reason: ExitReason::Failed,
                                    worker_id: wid,
                                    epoch,
                                    attempt,
                                    exit_code: -1,
                                    exited_at_unix_ms: unix_ms(),
                                    cpu_usec_total: 0,
                                    mem_byte_ms_total: 0,
                                },
                                format!(
                                    "all live workers remained excluded for {}ms",
                                    self.all_excluded_timeout_ms
                                ),
                            ))
                        } else {
                            None
                        }
                    } else {
                        earliest_retry = Some(earliest_retry.map_or(deadline, |e| e.min(deadline)));
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(exit_pair) = timed_out_exit {
                timed_out_exits.push(exit_pair);
                continue;
            }
            if all_live_excluded {
                if let Some(exp) = earliest_excl_expiry {
                    earliest_retry = Some(earliest_retry.map_or(exp, |e| e.min(exp)));
                }
                self.pending_queue.push_back(job_id);
                continue;
            }

            if let Some(retry_at) = retry_after
                && now < retry_at
            {
                earliest_retry = Some(earliest_retry.map_or(retry_at, |e| e.min(retry_at)));
                self.pending_queue.push_back(job_id);
                continue;
            }

            if self.is_job_region_cordoned(job_id) {
                self.pending_queue.push_back(job_id);
                continue;
            }

            let job = self.jobs.get(&job_id).expect("checked above");
            // Refuse to wrap or saturate Attempt / PlacementEpoch counters.
            let Some(cand) = self.candidate(job_id, job, now) else {
                if let Some(j) = self.jobs.get_mut(&job_id) {
                    j.queued = false;
                }
                continue;
            };
            ready_jobs.push(cand);
        }

        if ready_jobs.is_empty() && !self.batch_fill_due(now) {
            return (Vec::new(), earliest_retry, timed_out_exits);
        }

        self.worker_table.refresh_host_eligibility(now);
        self.worker_table.sync_soa_bytes();

        let mut dispatches = Vec::new();
        let refreshed_gpus = self.refresh_gpu_jobs(&ready_jobs);
        for chunk in ready_jobs.chunks(MAX_SPAWN_BATCH_ITEMS) {
            self.place_candidates(
                chunk,
                plugin_host,
                placement_hook_chain,
                hook_chain_evals,
                unsupported_kind_refusals,
                now,
                &mut dispatches,
            );
        }
        // Batch fill runs after the ordinary pass has offered every ready job, and only when that
        // pass dispatched nothing, so it takes nothing a waiting job could have used this pass.
        if dispatches.is_empty() && self.batch_fill_due(now) {
            let fill = self.batch_fill_candidates(membership_shards, now);
            if !refreshed_gpus {
                self.refresh_gpu_jobs(&fill);
            }
            self.place_candidates(
                &fill,
                plugin_host,
                placement_hook_chain,
                hook_chain_evals,
                unsupported_kind_refusals,
                now,
                &mut dispatches,
            );
            if dispatches.is_empty() {
                self.batch_fill_after = Some(now + BATCH_FILL_BACKOFF);
            } else {
                self.batch_fill_after = None;
                self.batch_backlog.rewind();
            }
        }

        (dispatches, earliest_retry, timed_out_exits)
    }

    pub(super) fn refresh_gpu_jobs(&mut self, candidates: &[CandidateJob]) -> bool {
        if !candidates.iter().any(|c| c.request.gpu_count > 0) {
            return false;
        }
        self.worker_table.gpu_jobs.clear();
        for job in self.jobs.values() {
            if job.request.gpu_count > 0
                && let Some(active) = &job.active_placement
            {
                self.worker_table
                    .gpu_jobs
                    .entry(active.worker_id)
                    .or_default()
                    .push((job.request.gpu_kind, job.request.gpu_count));
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn place_candidates(
        &mut self,
        chunk: &[CandidateJob],
        plugin_host: &PluginHost,
        placement_hook_chain: Option<&HookChainHandle<BurstPlacementContext, Option<WorkerId>>>,
        hook_chain_evals: &AtomicU64,
        unsupported_kind_refusals: &AtomicU64,
        now: Instant,
        dispatches: &mut Vec<DispatchItem>,
    ) {
        if chunk.is_empty() {
            return;
        }
        let leader_term = self.leader_term;
        let chosen_workers: Vec<Option<WorkerId>> = if placement_hook_chain.is_some() {
            Vec::new()
        } else {
            let batch_reqs: Vec<BatchPlacementRequest> =
                chunk.iter().map(|c| c.batch_req.clone()).collect();
            let result = plugin_host.place_batch(
                &self.worker_table,
                &self.reservations,
                &batch_reqs,
                self.placement_seed,
                now,
            );
            result.decisions.into_iter().map(|d| d.worker_id).collect()
        };

        for (idx, cand) in chunk.iter().enumerate() {
            let chosen_worker_id = if let Some(chain) = placement_hook_chain {
                let ctx = self.build_hook_chain_context(cand);
                let outcome = chain.evaluate(&ctx);
                hook_chain_evals.fetch_add(1, Ordering::Relaxed);
                outcome.action
            } else {
                chosen_workers[idx]
            };
            let target = chosen_worker_id.and_then(|worker_id| {
                let worker = self.workers.get(&worker_id)?;
                // Membership can advertise a replacement before its spawn session connects.
                if crate::stages::check_runtime(
                    cand.request.runtime,
                    worker.probe.vivid,
                    worker.probe.vivid_partial_restore,
                )
                .is_err()
                {
                    self.exclude_worker_for_job(
                        cand.job_id,
                        worker_id,
                        ExclusionKind::Transient,
                        now,
                    );
                    return None;
                }
                Some((worker_id, worker.lease_term, Arc::clone(&worker.outbound)))
            });
            let Some((worker_id, lease_term, outbound)) = target else {
                // Keep in queue for future worker joins or capacity releases without
                // stalling later items (e.g., Spot jobs behind a waiting on-demand job).
                // A waiting batch job stays in the backlog instead.
                if self
                    .jobs
                    .get(&cand.job_id)
                    .is_some_and(|j| j.batch_promote_at.is_none())
                {
                    self.pending_queue.push_back(cand.job_id);
                }
                continue;
            };

            let attempt = Attempt(cand.next_attempt);
            let epoch = cand.next_epoch;
            // Construct and validate SpawnItem BEFORE recording any worker reservation
            // or mutating job state so unsupported/invalid requests never reserve capacity.
            let spawn_item = match build_spawn_item(cand.job_id, &cand.request, attempt, epoch) {
                Ok(item) => item,
                Err(err) => {
                    let create_log_index = self
                        .jobs
                        .remove(&cand.job_id)
                        .map_or(0, |j| j.create_log_index);
                    let refusal = RefusalKind::from_spawn_error(err);
                    if self.record_refused_job(cand.job_id, create_log_index, refusal) {
                        let count = if matches!(err, SpawnBuildError::UnsupportedJobKind(_)) {
                            unsupported_kind_refusals
                                .fetch_add(1, Ordering::Relaxed)
                                .saturating_add(1)
                        } else {
                            unsupported_kind_refusals.load(Ordering::Relaxed)
                        };
                        self.diagnostics.send(format!(
                            "rvisor-infra-scheduler: refusing job {} in dispatch build: {err} (total_unsupported_kind_refusals={count})",
                            cand.job_id
                        ));
                    }
                    continue;
                }
            };

            let limits = JobLimits {
                cpu_millis: cand.request.cpu_millis,
                memory_mib: cand.request.memory_mib,
            };
            if cand.request.gpu_count > 0 {
                self.worker_table
                    .gpu_jobs
                    .entry(worker_id)
                    .or_default()
                    .push((cand.request.gpu_kind, cand.request.gpu_count));
            }
            let res_seq = self.reservations.record(
                worker_id,
                cand.job_id,
                limits.cpu_millis,
                limits.memory_mib,
            );

            let job = self.jobs.get_mut(&cand.job_id).expect("tracked job exists");
            if let Some(at) = job.batch_promote_at {
                self.batch_backlog.remove(at, cand.job_id);
            }
            job.next_attempt = cand.following_attempt;
            job.next_epoch = PlacementEpoch(cand.following_epoch);
            job.queued = false;
            job.retry_after = None;
            job.phase = JobPhase::Placed;
            job.active_placement = Some(ActivePlacement {
                worker_id,
                lease_term,
                leader_term,
                attempt,
                epoch,
                reserved: true,
                reservation_seq: Some(res_seq),
                committing: true,
                admitted: false,
                ready: false,
                control_endpoint: None,
            });

            let placement_record = PlacementRecord::assigned(
                cand.job_id,
                worker_id,
                attempt,
                epoch,
                // Keep the unset marker for an invalid id from outside log admission.
                cand.job_id.private_network_id().unwrap_or(0),
                0,
                unix_now_ms(),
            );

            dispatches.push(DispatchItem {
                job_id: cand.job_id,
                worker_id,
                lease_term,
                leader_term,
                outbound,
                placement_record,
                spawn_item,
            });
        }
    }
}

pub(super) struct CandidateJob {
    pub(super) job_id: JobId,
    pub(super) request: JobCreateRequest,
    pub(super) next_attempt: u32,
    pub(super) following_attempt: u32,
    pub(super) next_epoch: PlacementEpoch,
    pub(super) following_epoch: u64,
    pub(super) batch_req: BatchPlacementRequest,
}

impl CandidateJob {
    pub(super) fn new(job_id: JobId, job: &TrackedJob, excluded: Vec<WorkerId>) -> Option<Self> {
        Some(Self {
            job_id,
            request: job.request,
            next_attempt: job.next_attempt,
            following_attempt: job.next_attempt.checked_add(1)?,
            next_epoch: job.next_epoch,
            following_epoch: job.next_epoch.0.checked_add(1)?,
            batch_req: BatchPlacementRequest::new(job_id, job.request).with_excluded(excluded),
        })
    }
}
