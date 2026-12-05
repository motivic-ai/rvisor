//! Core data types held inside `SchedulerState`.

use std::collections::HashMap;
#[cfg(test)]
use std::panic::Location;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_protocol::{
    Attempt, CancelStatus, DrainResponse, ExitRecord, GpuClass, HostProbe, JobCreateRequest, JobId,
    LeaderTerm, LeaseTerm, PlacementEpoch, PlacementRecord, RequestId, ShapeClassId, SpawnItem,
    TerminateResponse, WorkerId,
};

use crate::plugin::BatchPlacementRequest;
use crate::reservations::ReservationTracker;
use crate::table::{WorkerLocality, WorkerTable};
use crate::wire::WorkerOutbound;

pub(in crate::scheduler) struct SlotState<T> {
    pub(in crate::scheduler) value: Option<T>,
    pub(in crate::scheduler) disconnected: bool,
}

pub(in crate::scheduler) struct ReplySlot<T> {
    pub(in crate::scheduler) state: Mutex<SlotState<T>>,
    pub(in crate::scheduler) cv: Condvar,
}

impl<T> ReplySlot<T> {
    pub(in crate::scheduler) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SlotState {
                value: None,
                disconnected: false,
            }),
            cv: Condvar::new(),
        })
    }

    pub(in crate::scheduler) fn deliver(&self, value: T) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.value = Some(value);
        self.cv.notify_all();
    }

    pub(in crate::scheduler) fn disconnect(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.disconnected = true;
        self.cv.notify_all();
    }

    pub(in crate::scheduler) fn wait_until(
        &self,
        deadline: Instant,
        stop: &AtomicBool,
    ) -> Option<T> {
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

pub(in crate::scheduler) struct PendingCancel {
    pub(in crate::scheduler) request_id: RequestId,
    pub(in crate::scheduler) attempt: Attempt,
    pub(in crate::scheduler) slot: Arc<ReplySlot<CancelStatus>>,
}

pub(in crate::scheduler) type RpcWaiterKey = (WorkerId, LeaseTerm, u64);

pub(in crate::scheduler) struct WorkerEntry {
    pub(in crate::scheduler) worker_id: WorkerId,
    pub(in crate::scheduler) identity: String,
    pub(in crate::scheduler) spiffe_uri: String,
    pub(in crate::scheduler) listen_addr: String,
    pub(in crate::scheduler) tunnel_addr: String,
    pub(in crate::scheduler) probe: HostProbe,
    pub(in crate::scheduler) shape_class: ShapeClassId,
    pub(in crate::scheduler) locality: WorkerLocality,
    pub(in crate::scheduler) lease_term: LeaseTerm,
    pub(in crate::scheduler) lease_expires_at: Instant,
    pub(in crate::scheduler) lease_reap_signaled: bool,
    pub(in crate::scheduler) draining: bool,
    /// Per-connection wire frame sequence number of the latest accepted `LeaseRenewRequest`.
    /// A `TelemetryBatch` read from the wire before that sequence must not overwrite `draining`.
    pub(in crate::scheduler) last_renew_frame_seq: u64,
    pub(in crate::scheduler) outbound: Arc<WorkerOutbound>,
}

impl WorkerEntry {
    pub(in crate::scheduler) fn to_summary(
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
            spiffe_uri: self.spiffe_uri.clone(),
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
pub(in crate::scheduler) enum JobPhase {
    Pending,
    Placed,
}

#[derive(Clone, Debug)]
pub(in crate::scheduler) struct ActivePlacement {
    pub(in crate::scheduler) worker_id: WorkerId,
    pub(in crate::scheduler) lease_term: LeaseTerm,
    pub(in crate::scheduler) leader_term: LeaderTerm,
    pub(in crate::scheduler) attempt: Attempt,
    pub(in crate::scheduler) epoch: PlacementEpoch,
    pub(in crate::scheduler) reserved: bool,
    pub(in crate::scheduler) reservation_seq: Option<u64>,
    /// `true` while `append_placement` is in flight so `cancel_placement` waits
    /// until the commit finishes before deciding whether to cancel or re-place.
    pub(in crate::scheduler) committing: bool,
    pub(in crate::scheduler) admitted: bool,
    pub(in crate::scheduler) ready: bool,
    pub(in crate::scheduler) control_endpoint: Option<String>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(in crate::scheduler) enum ExclusionKind {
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
pub(in crate::scheduler) struct ExclusionEntry {
    pub(in crate::scheduler) kind: ExclusionKind,
    /// `None` for permanent exclusions (`InvalidSpec`); `Some(instant)` for expiring exclusions.
    pub(in crate::scheduler) expires_at: Option<Instant>,
    /// Number of consecutive exclusions recorded for this worker (for exponential backoff).
    pub(in crate::scheduler) strikes: u32,
}

impl ExclusionEntry {
    pub(in crate::scheduler) fn is_active(&self, now: Instant) -> bool {
        self.expires_at.is_none_or(|exp| now < exp)
    }
}

#[derive(Clone, Debug)]
pub(in crate::scheduler) struct PendingExit {
    pub(in crate::scheduler) record: ExitRecord,
    pub(in crate::scheduler) ready_failure_message: Option<String>,
    pub(in crate::scheduler) ready_reported: bool,
    pub(in crate::scheduler) retry_after: Instant,
    pub(in crate::scheduler) attempts: u32,
}

pub(in crate::scheduler) struct TrackedJob {
    pub(in crate::scheduler) create_log_index: u64,
    pub(in crate::scheduler) request: JobCreateRequest,
    pub(in crate::scheduler) next_attempt: u32,
    pub(in crate::scheduler) next_epoch: PlacementEpoch,
    pub(in crate::scheduler) excluded_workers: HashMap<WorkerId, ExclusionEntry>,
    /// When this job first observed every live worker actively excluded.
    pub(in crate::scheduler) all_excluded_since: Option<Instant>,
    /// Most recent committed placement `(worker_id, attempt, epoch)` in the request log,
    /// retained while `Pending` after a refusal/cancel so an all-excluded timeout exit
    /// can target the log's current placement.
    pub(in crate::scheduler) last_committed_placement: Option<(WorkerId, Attempt, PlacementEpoch)>,
    pub(in crate::scheduler) phase: JobPhase,
    pub(in crate::scheduler) queued: bool,
    /// `true` once a scheduler-initiated terminal exit is in flight or queued for retry.
    pub(in crate::scheduler) exiting: bool,
    pub(in crate::scheduler) retry_after: Option<Instant>,
    pub(in crate::scheduler) consecutive_failures: u32,
    pub(in crate::scheduler) active_placement: Option<ActivePlacement>,
    pub(in crate::scheduler) batch_promote_at: Option<Instant>,
    /// Exact [`GpuClass`] required when restoring a GPU snapshot (default-on unless
    /// `CreateFlags::allow_gpu_cross_driver_resume()` is set, #1778).
    pub(in crate::scheduler) gpu_exact_class: Option<GpuClass>,
    /// Baked Vivid CPU generation tag / fail-closed `machine_view_digest` required when
    /// restoring a Vivid snapshot (`#2156`).
    pub(in crate::scheduler) vivid_snapshot_view: Option<rvisor_infra_log::VividSnapshotView>,
}

pub(in crate::scheduler) struct DispatchItem {
    pub(in crate::scheduler) job_id: JobId,
    pub(in crate::scheduler) worker_id: WorkerId,
    pub(in crate::scheduler) lease_term: LeaseTerm,
    pub(in crate::scheduler) leader_term: LeaderTerm,
    pub(in crate::scheduler) outbound: Arc<WorkerOutbound>,
    pub(in crate::scheduler) placement_record: PlacementRecord,
    pub(in crate::scheduler) spawn_item: SpawnItem,
}

pub(in crate::scheduler) struct DisconnectedRpcs {
    pub(in crate::scheduler) cancels: Vec<Arc<ReplySlot<CancelStatus>>>,
    pub(in crate::scheduler) drains: Vec<Arc<ReplySlot<DrainResponse>>>,
    pub(in crate::scheduler) terminates: Vec<Arc<ReplySlot<TerminateResponse>>>,
}

impl DisconnectedRpcs {
    pub(in crate::scheduler) fn notify_all(self) {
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
pub(in crate::scheduler) enum PlacementEvent {
    Pass,
    WaitReturned((Instant, &'static Location<'static>), bool),
}

pub(in crate::scheduler) struct CandidateJob {
    pub(in crate::scheduler) job_id: JobId,
    pub(in crate::scheduler) request: JobCreateRequest,
    pub(in crate::scheduler) next_attempt: u32,
    pub(in crate::scheduler) following_attempt: u32,
    pub(in crate::scheduler) next_epoch: PlacementEpoch,
    pub(in crate::scheduler) following_epoch: u64,
    pub(in crate::scheduler) batch_req: BatchPlacementRequest,
    pub(in crate::scheduler) gpu_exact_class: Option<GpuClass>,
    pub(in crate::scheduler) vivid_snapshot_view: Option<rvisor_infra_log::VividSnapshotView>,
}

impl CandidateJob {
    pub(in crate::scheduler) fn new(
        job_id: JobId,
        job: &TrackedJob,
        excluded: Vec<WorkerId>,
    ) -> Option<Self> {
        Some(Self {
            job_id,
            request: job.request,
            next_attempt: job.next_attempt,
            following_attempt: job.next_attempt.checked_add(1)?,
            next_epoch: job.next_epoch,
            following_epoch: job.next_epoch.0.checked_add(1)?,
            batch_req: BatchPlacementRequest::new(job_id, job.request).with_excluded(excluded),
            gpu_exact_class: job.gpu_exact_class.clone(),
            vivid_snapshot_view: job.vivid_snapshot_view.clone(),
        })
    }
}
