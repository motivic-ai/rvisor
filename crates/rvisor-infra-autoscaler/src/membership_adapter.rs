//! Live membership adapter connecting `rvisor-infra-autoscaler`
//! ([`DrainOrchestrator`](crate::DrainOrchestrator) and
//! [`RolloutController`](crate::RolloutController)) to a replicated
//! `rvisor-infra-membership` cluster over `"RVMB"` TCP (or in-process).
//!
//! Provides:
//! - [`MembershipAutoscalerClient`]: leader-discovering, failover-capable client
//!   exposing `cordon_worker`, `confirm_terminated`, `complete_drain`,
//!   `list_workers`, and `subscribe_events`.
//! - [`MembershipDrainBackend`]: concrete [`DrainBackend`] adapter that commits
//!   real C0 cordons (`mark_draining`) with wall-clock-to-monotonic remaining
//!   duration conversion before draining, and exposes fast-path cloud-confirmed
//!   termination (`mark_cloud_terminated_fenced`) atomically fenced on exact
//!   `LeaseTerm` equality inside C0's Raft state machine.
//! - Conversion helpers bridging C0 [`WorkerRecord`]s and [`MembershipEvent`]s
//!   directly into [`WorkerDrainTarget`], [`WorkerRolloutState`], and [`WorkerEvent`].

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_infra_membership::{
    DepartureReason, MAX_LEASE_DURATION_MS, MembershipClient, MembershipError, MembershipEvent,
    MembershipNode, RegionStatusRecord, RemoteEventStream, WorkerRecord,
};
use rvisor_protocol::{
    BlobId, JobId, LeaseTerm, PlacementEpoch, ShapeClassId, WorkerId, format_worker_id,
};

use crate::cloud::CloudInstanceId;
use crate::drain::{
    CordonAck, DrainBackend, HostedJob, MaintenanceNotice, SnapshotUploadOutcome, WorkerDrainTarget,
};
use crate::error::AutoscalerError;
use crate::rollout::{WorkerEvent, WorkerRolloutState};
use crate::signals::{GpuClassSpec, HardwareProfile, Locality};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_MAX_LEADER_ATTEMPTS: usize = 16;
const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(25);
const MAX_RETRY_BACKOFF: Duration = Duration::from_millis(250);
const DEFAULT_REBALANCE_CORDON_DURATION_MS: u64 = 300_000;

/// Configuration for [`MembershipAutoscalerClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MembershipAutoscalerConfig {
    /// Candidate C0 membership `"RVMB"` TCP replica addresses.
    pub addrs: Vec<SocketAddr>,
    /// Per-RPC TCP connect and read/write timeout.
    pub rpc_timeout: Duration,
    /// Maximum failover passes across replicas when a leader election is in progress.
    pub max_leader_attempts: usize,
    /// Initial backoff between failover passes (grows exponentially up to 250ms).
    pub retry_backoff: Duration,
}

impl MembershipAutoscalerConfig {
    pub fn new(addrs: Vec<SocketAddr>) -> Self {
        Self {
            addrs,
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            max_leader_attempts: DEFAULT_MAX_LEADER_ATTEMPTS,
            retry_backoff: DEFAULT_RETRY_BACKOFF,
        }
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    pub fn with_max_leader_attempts(mut self, attempts: usize) -> Self {
        self.max_leader_attempts = attempts.max(1);
        self
    }

    pub fn with_retry_backoff(mut self, backoff: Duration) -> Self {
        self.retry_backoff = backoff;
        self
    }

    pub fn validate(&self) -> Result<(), AutoscalerError> {
        if self.addrs.is_empty() {
            return Err(AutoscalerError::InvalidConfig(
                "membership autoscaler client requires at least one address",
            ));
        }
        if self.rpc_timeout.is_zero() {
            return Err(AutoscalerError::InvalidConfig(
                "membership autoscaler rpc_timeout must be > 0",
            ));
        }
        Ok(())
    }
}

fn exponential_retry_delay(base: Duration, pass: usize) -> Duration {
    let shift = (pass as u32).min(4);
    let cap = MAX_RETRY_BACKOFF.max(base);
    base.saturating_mul(1u32 << shift).min(cap)
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Convert an absolute wall-clock Unix epoch millisecond deadline into a bounded
/// relative monotonic duration in milliseconds suitable for C0 `mark_draining`.
pub fn unix_deadline_to_relative_drain_ms(drain_until_unix_ms: u64, now_unix_ms: u64) -> u64 {
    drain_until_unix_ms
        .saturating_sub(now_unix_ms)
        .clamp(1, MAX_LEASE_DURATION_MS)
}

enum ClientBackend {
    Tcp {
        addrs: Vec<SocketAddr>,
        preferred_leader: AtomicUsize,
        rpc_timeout: Duration,
        max_leader_attempts: usize,
        retry_backoff: Duration,
    },
    InProcess {
        node: Arc<MembershipNode>,
    },
}

/// Concrete `rvisor-infra-membership` client for autoscaler drain and rollout control.
#[derive(Clone)]
pub struct MembershipAutoscalerClient {
    backend: Arc<ClientBackend>,
}

impl fmt::Debug for MembershipAutoscalerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.backend {
            ClientBackend::Tcp {
                addrs, rpc_timeout, ..
            } => f
                .debug_struct("MembershipAutoscalerClient::Tcp")
                .field("addrs", addrs)
                .field("rpc_timeout", rpc_timeout)
                .finish(),
            ClientBackend::InProcess { node } => f
                .debug_struct("MembershipAutoscalerClient::InProcess")
                .field("node_id", &node.node_id())
                .finish(),
        }
    }
}

impl MembershipAutoscalerClient {
    /// Construct a TCP-backed client targeting one or more C0 membership replica addresses.
    pub fn new(addrs: Vec<SocketAddr>) -> Result<Self, AutoscalerError> {
        Self::with_config(MembershipAutoscalerConfig::new(addrs))
    }

    /// Construct a TCP-backed client with explicit timeouts and failover settings.
    pub fn with_config(config: MembershipAutoscalerConfig) -> Result<Self, AutoscalerError> {
        config.validate()?;
        Ok(Self {
            backend: Arc::new(ClientBackend::Tcp {
                addrs: config.addrs,
                preferred_leader: AtomicUsize::new(0),
                rpc_timeout: config.rpc_timeout,
                max_leader_attempts: config.max_leader_attempts,
                retry_backoff: config.retry_backoff,
            }),
        })
    }

    /// Construct an in-process client attached directly to a [`MembershipNode`].
    pub fn from_node(node: Arc<MembershipNode>) -> Self {
        Self {
            backend: Arc::new(ClientBackend::InProcess { node }),
        }
    }

    /// Cordon `worker_id` under `lease_term` as draining for `drain_duration_ms`
    /// monotonic milliseconds by committing `MarkDraining` to the C0 membership cluster.
    pub fn cordon_worker(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_duration_ms: u64,
    ) -> Result<WorkerRecord, AutoscalerError> {
        match &*self.backend {
            ClientBackend::InProcess { node } => node
                .mark_draining(worker_id, lease_term, drain_duration_ms)
                .map_err(map_membership_error),
            ClientBackend::Tcp { .. } => self.execute_on_tcp_leader(|client| {
                client.mark_draining(worker_id, lease_term, drain_duration_ms)
            }),
        }
    }

    /// Commit fast-path cloud-confirmed termination for `(worker_id, lease_term)` to C0,
    /// bypassing the monotonic lease TTL so scheduler shards evict the worker immediately.
    ///
    /// Enforces atomic strict `lease_term` equality fencing inside C0's Raft state
    /// machine via `mark_cloud_terminated_fenced`, rejecting both stale lower terms
    /// (e.g. worker already rejoined under a higher `LeaseTerm`) and bogus higher terms
    /// in a single round-trip with zero TOCTOU window.
    pub fn confirm_terminated(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, AutoscalerError> {
        match &*self.backend {
            ClientBackend::InProcess { node } => node
                .mark_cloud_terminated_fenced(worker_id, lease_term)
                .map_err(map_membership_error),
            ClientBackend::Tcp { .. } => self.execute_on_tcp_leader(|client| {
                client.mark_cloud_terminated_fenced(worker_id, lease_term)
            }),
        }
    }

    /// Mark a draining worker as cleanly departed once job evacuation finishes.
    pub fn complete_drain(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, AutoscalerError> {
        match &*self.backend {
            ClientBackend::InProcess { node } => node
                .mark_drain_completed(worker_id, lease_term)
                .map_err(map_membership_error),
            ClientBackend::Tcp { .. } => self
                .execute_on_tcp_leader(|client| client.mark_drain_completed(worker_id, lease_term)),
        }
    }

    /// Fetch the live (non-departed) worker inventory from C0 via linearizable leader read.
    pub fn list_workers(&self) -> Result<Vec<WorkerRecord>, AutoscalerError> {
        self.list_all_workers(false)
    }

    /// Fetch the replicated worker inventory from C0, optionally including departed workers.
    pub fn list_all_workers(
        &self,
        include_departed: bool,
    ) -> Result<Vec<WorkerRecord>, AutoscalerError> {
        match &*self.backend {
            ClientBackend::InProcess { node } => node
                .list_workers(include_departed)
                .map_err(map_membership_error),
            ClientBackend::Tcp { .. } => {
                self.execute_on_tcp_leader(|client| client.list_workers(include_departed))
            }
        }
    }

    /// Fetch live workers converted directly into [`WorkerRolloutState`] entries
    /// ready for [`crate::RolloutController::plan_step`].
    pub fn rollout_fleet_snapshot(&self) -> Result<Vec<WorkerRolloutState>, AutoscalerError> {
        let records = self.list_workers()?;
        Ok(records
            .iter()
            .map(|rec| worker_record_to_rollout_state(rec, false))
            .collect())
    }

    /// Fetch the replicated regional health statuses from membership via linearizable leader read.
    pub fn list_region_statuses(&self) -> Result<Vec<RegionStatusRecord>, AutoscalerError> {
        match &*self.backend {
            ClientBackend::InProcess { node } => {
                node.list_region_statuses().map_err(map_membership_error)
            }
            ClientBackend::Tcp { .. } => {
                self.execute_on_tcp_leader(MembershipClient::list_region_statuses)
            }
        }
    }

    /// Open a live TCP event stream subscribed to the current C0 membership leader
    /// (without replaying initial workers).
    pub fn subscribe_events(&self) -> Result<RemoteEventStream, AutoscalerError> {
        self.subscribe_events_with_initial(false)
    }

    /// Open a live TCP event stream subscribed to the current C0 membership leader.
    pub fn subscribe_events_with_initial(
        &self,
        send_initial_workers: bool,
    ) -> Result<RemoteEventStream, AutoscalerError> {
        let ClientBackend::Tcp {
            addrs,
            preferred_leader,
            rpc_timeout,
            max_leader_attempts,
            retry_backoff,
        } = &*self.backend
        else {
            return Err(AutoscalerError::InvalidConfig(
                "subscribe_events TCP stream requires a TCP-backed MembershipAutoscalerClient",
            ));
        };

        let n = addrs.len();
        let mut last_err: Option<String> = None;

        for pass in 0..*max_leader_attempts {
            let start = preferred_leader.load(Ordering::Acquire) % n;
            for offset in 0..n {
                let idx = (start + offset) % n;
                let addr = addrs[idx];
                let mut probe = match MembershipClient::connect_timeout(addr, *rpc_timeout) {
                    Ok(c) => c,
                    Err(err) => {
                        last_err = Some(format!("connect {addr}: {err}"));
                        continue;
                    }
                };
                match probe.ping() {
                    Ok(pong) if pong.is_leader => {
                        match probe.subscribe_events(send_initial_workers) {
                            Ok(stream) => {
                                preferred_leader.store(idx, Ordering::Release);
                                return Ok(stream);
                            }
                            Err(err) => {
                                last_err = Some(format!("subscribe {addr}: {err}"));
                            }
                        }
                    }
                    Ok(_) => {
                        last_err = Some(format!("{addr} is not membership leader"));
                    }
                    Err(err) => {
                        last_err = Some(format!("ping {addr}: {err}"));
                    }
                }
            }
            if pass + 1 < *max_leader_attempts && !retry_backoff.is_zero() {
                thread::sleep(exponential_retry_delay(*retry_backoff, pass));
            }
        }

        Err(AutoscalerError::Transport(last_err.unwrap_or_else(|| {
            "no reachable membership leader for event subscription".into()
        })))
    }

    fn execute_on_tcp_leader<T, F>(&self, mut op: F) -> Result<T, AutoscalerError>
    where
        F: FnMut(&mut MembershipClient) -> Result<T, MembershipError>,
    {
        let ClientBackend::Tcp {
            addrs,
            preferred_leader,
            rpc_timeout,
            max_leader_attempts,
            retry_backoff,
        } = &*self.backend
        else {
            unreachable!("execute_on_tcp_leader called on non-TCP backend");
        };

        let n = addrs.len();
        let mut last_err: Option<String> = None;

        for pass in 0..*max_leader_attempts {
            let start = preferred_leader.load(Ordering::Acquire) % n;

            for offset in 0..n {
                let idx = (start + offset) % n;
                let addr = addrs[idx];
                let mut client = match MembershipClient::connect_timeout(addr, *rpc_timeout) {
                    Ok(c) => c,
                    Err(err) => {
                        last_err = Some(format!("connect {addr}: {err}"));
                        continue;
                    }
                };
                match op(&mut client) {
                    Ok(val) => {
                        preferred_leader.store(idx, Ordering::Release);
                        return Ok(val);
                    }
                    Err(MembershipError::NotLeader { .. }) => {
                        last_err = Some(format!("{addr} is not membership leader"));
                    }
                    Err(err @ MembershipError::StaleLeaseTerm { .. })
                    | Err(err @ MembershipError::WorkerNotFound(_))
                    | Err(err @ MembershipError::WorkerDeparted { .. })
                    | Err(err @ MembershipError::InvalidRequest(_))
                    | Err(err @ MembershipError::Remote { .. }) => {
                        return Err(map_membership_error(err));
                    }
                    Err(err) => {
                        last_err = Some(format!("rpc {addr}: {err}"));
                    }
                }
            }

            if pass + 1 < *max_leader_attempts && !retry_backoff.is_zero() {
                thread::sleep(exponential_retry_delay(*retry_backoff, pass));
            }
        }

        Err(AutoscalerError::Transport(
            last_err.unwrap_or_else(|| "no reachable membership leader".into()),
        ))
    }
}

fn map_membership_error(err: MembershipError) -> AutoscalerError {
    match err {
        MembershipError::Io(io_err) => AutoscalerError::Io(io_err),
        MembershipError::Timeout
        | MembershipError::Stopped
        | MembershipError::ConnectionPoisoned
        | MembershipError::NotLeader { .. } => AutoscalerError::Transport(err.to_string()),
        other => AutoscalerError::Drain(other.to_string()),
    }
}

/// Concrete [`DrainBackend`] adapter committing real C0 membership cordons
/// (`mark_draining`) and delegating per-job snapshot/resume/terminate work to `inner`.
pub struct MembershipDrainBackend<B> {
    membership: MembershipAutoscalerClient,
    inner: B,
    rebalance_cordon_duration_ms: u64,
}

impl<B> MembershipDrainBackend<B> {
    /// Wrap a job-level drain executor `inner` with live C0 membership coordination.
    pub fn new(membership: MembershipAutoscalerClient, inner: B) -> Self {
        Self {
            membership,
            inner,
            rebalance_cordon_duration_ms: DEFAULT_REBALANCE_CORDON_DURATION_MS,
        }
    }

    /// Override the monotonic drain duration recorded in C0 on rebalance cordons.
    pub fn with_rebalance_cordon_duration_ms(mut self, duration_ms: u64) -> Self {
        self.rebalance_cordon_duration_ms = duration_ms.clamp(1, MAX_LEASE_DURATION_MS);
        self
    }

    /// Access the underlying [`MembershipAutoscalerClient`].
    pub fn membership(&self) -> &MembershipAutoscalerClient {
        &self.membership
    }

    /// Access the inner job-level [`DrainBackend`].
    pub fn inner(&self) -> &B {
        &self.inner
    }

    /// Mutably access the inner job-level [`DrainBackend`].
    pub fn inner_mut(&mut self) -> &mut B {
        &mut self.inner
    }

    /// Commit fast-path cloud-confirmed termination for `(worker_id, lease_term)` on C0.
    pub fn confirm_worker_terminated(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, AutoscalerError> {
        self.membership.confirm_terminated(worker_id, lease_term)
    }

    /// Commit clean drain completion for `(worker_id, lease_term)` on C0.
    pub fn complete_worker_drain(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, AutoscalerError> {
        self.membership.complete_drain(worker_id, lease_term)
    }
}

impl<B: DrainBackend> DrainBackend for MembershipDrainBackend<B> {
    fn cordon_and_flush(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_unix_ms: u64,
    ) -> Result<CordonAck, AutoscalerError> {
        // Convert absolute wall-clock Unix epoch deadline to a bounded relative monotonic
        // duration for C0 `mark_draining`, then forward the original deadline to `inner`.
        let relative_drain_ms =
            unix_deadline_to_relative_drain_ms(drain_until_unix_ms, current_unix_ms());
        self.membership
            .cordon_worker(worker_id, lease_term, relative_drain_ms)?;
        self.inner
            .cordon_and_flush(worker_id, lease_term, drain_until_unix_ms)
    }

    fn apply_rebalance_cordon(
        &mut self,
        worker_id: WorkerId,
        new_pass_interval_ms: u64,
    ) -> Result<(), AutoscalerError> {
        let workers = self.membership.list_workers()?;
        let rec = workers
            .iter()
            .find(|w| w.worker_id == worker_id)
            .ok_or_else(|| {
                AutoscalerError::Drain(format!(
                    "cannot apply rebalance cordon: worker {} not found in membership",
                    format_worker_id(worker_id)
                ))
            })?;
        self.membership.cordon_worker(
            worker_id,
            rec.lease_term,
            self.rebalance_cordon_duration_ms,
        )?;
        self.inner
            .apply_rebalance_cordon(worker_id, new_pass_interval_ms)
    }

    fn notify_maintenance(
        &mut self,
        worker_id: WorkerId,
        job_id: JobId,
        notice: &MaintenanceNotice,
    ) -> Result<(), AutoscalerError> {
        self.inner.notify_maintenance(worker_id, job_id, notice)
    }

    fn stop_and_upload_snapshot(
        &mut self,
        source_worker: WorkerId,
        job: &HostedJob,
        cutoff_unix_ms: u64,
        now_unix_ms: u64,
    ) -> Result<SnapshotUploadOutcome, AutoscalerError> {
        self.inner
            .stop_and_upload_snapshot(source_worker, job, cutoff_unix_ms, now_unix_ms)
    }

    fn commit_and_resume(
        &mut self,
        job: &HostedJob,
        target_worker: WorkerId,
        new_epoch: PlacementEpoch,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.inner
            .commit_and_resume(job, target_worker, new_epoch, manifest)
    }

    fn record_stopped_with_snapshot(
        &mut self,
        job: &HostedJob,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.inner.record_stopped_with_snapshot(job, manifest)
    }

    fn terminate_job(
        &mut self,
        source_worker: WorkerId,
        job: &HostedJob,
    ) -> Result<(), AutoscalerError> {
        self.inner.terminate_job(source_worker, job)
    }
}

/// Convert a C0 [`WorkerRecord`] into a [`WorkerRolloutState`] for [`crate::RolloutController`].
pub fn worker_record_to_rollout_state(
    rec: &WorkerRecord,
    in_flight_upgrade: bool,
) -> WorkerRolloutState {
    let draining = rec.status.is_draining();
    WorkerRolloutState {
        worker_id: rec.worker_id,
        current_build: rec.probe.warden_build_digest,
        reclaimable: rec.probe.reclaimable,
        has_reclaim_notice: draining && rec.probe.reclaimable,
        has_rebalance_cordon: false,
        draining,
        healthy: !rec.status.is_departed(),
        in_flight_upgrade,
    }
}

/// Extract autoscaler [`GpuClassSpec`] entries from a C0 [`WorkerRecord`]'s
/// `probe.gpu_classes`.
pub fn gpu_classes_from_worker_record(rec: &WorkerRecord) -> Vec<GpuClassSpec> {
    GpuClassSpec::from_gpu_slot_classes(&rec.probe.gpu_classes)
}

/// Convert a C0 [`WorkerRecord`] into a [`WorkerDrainTarget`] for [`crate::DrainOrchestrator`].
pub fn worker_record_to_drain_target(
    rec: &WorkerRecord,
    shape_class: ShapeClassId,
    free_cpu_millis: u32,
    free_memory_mib: u32,
    active_jobs: u32,
) -> WorkerDrainTarget {
    let hardware = if !rec.probe.gpu_classes.is_empty() {
        HardwareProfile::from_probe(&rec.probe)
    } else {
        None
    };
    WorkerDrainTarget {
        worker_id: rec.worker_id,
        shape_class,
        hardware,
        locality: Locality::new(
            rec.locality.region_id.clone(),
            rec.locality.az_id.clone(),
            rec.locality.vpc_id.clone(),
        ),
        probe: rec.probe.clone(),
        draining: rec.status.is_draining() || rec.status.is_departed(),
        rebalance_cordoned: rec.status.is_cordoned(),
        free_cpu_millis,
        free_memory_mib,
        active_jobs,
        available_warden_builds: Vec::new(),
    }
}

/// Translate a live C0 [`MembershipEvent`] into a rollout-controller [`WorkerEvent`]
/// when the transition represents spot churn or cloud termination.
///
/// - `WorkerDraining` is only mapped to [`WorkerEvent::SpotReclaimNotice`] when
///   `is_reclaimable == true` (never misclassifying non-spot maintenance, scale-down,
///   or rollout cordons as spot reclaim notices), converting C0's relative monotonic
///   `drain_until_ms` duration into an absolute wall-clock deadline via
///   `now_unix_ms.saturating_add(drain_until_ms)`.
/// - `WorkerDeparted { reason: DepartureReason::CloudTerminated, .. }` maps to
///   [`WorkerEvent::CloudInstanceTerminated`].
pub fn membership_event_to_rollout_event(
    ev: &MembershipEvent,
    is_reclaimable: bool,
    now_unix_ms: u64,
) -> Option<WorkerEvent> {
    match ev {
        MembershipEvent::WorkerDraining {
            worker_id,
            drain_until_ms,
            ..
        } => {
            if !is_reclaimable {
                return None;
            }
            Some(WorkerEvent::SpotReclaimNotice {
                worker_id: *worker_id,
                deadline_unix_ms: now_unix_ms.saturating_add(*drain_until_ms),
            })
        }
        MembershipEvent::WorkerDeparted {
            worker_id,
            reason: DepartureReason::CloudTerminated,
            ..
        } => Some(WorkerEvent::CloudInstanceTerminated {
            worker_id: *worker_id,
            instance_id: CloudInstanceId::new(format!("worker-{worker_id}")),
        }),
        MembershipEvent::WorkerJoined(_)
        | MembershipEvent::WorkerCordoned { .. }
        | MembershipEvent::WorkerUncordoned { .. }
        | MembershipEvent::WorkerDeparted { .. }
        | MembershipEvent::GroupReplicasUpdated { .. }
        | MembershipEvent::RegionStatusChanged(_) => None,
    }
}

#[cfg(test)]
#[path = "membership_adapter_test.rs"]
mod tests;
