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
//!   real C0 cordons (`mark_draining`) before draining and exposes fast-path
//!   cloud-confirmed termination (`mark_cloud_terminated`).
//! - Conversion helpers bridging C0 [`WorkerRecord`]s and [`MembershipEvent`]s
//!   directly into [`WorkerDrainTarget`], [`WorkerRolloutState`], and [`WorkerEvent`].

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_infra_membership::{
    DepartureReason, MembershipClient, MembershipError, MembershipEvent, MembershipNode,
    RemoteEventStream, WorkerRecord,
};
use rvisor_protocol::{BlobId, JobId, LeaseTerm, PlacementEpoch, ShapeClassId, WorkerId};

use crate::cloud::CloudInstanceId;
use crate::drain::{
    CordonAck, DrainBackend, HostedJob, MaintenanceNotice, SnapshotUploadOutcome, WorkerDrainTarget,
};
use crate::error::AutoscalerError;
use crate::rollout::{WorkerEvent, WorkerRolloutState};
use crate::signals::Locality;

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_MAX_LEADER_ATTEMPTS: usize = 6;
const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(25);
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
    /// Backoff between failover passes.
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

    /// Cordon `worker_id` under `lease_term` as draining until `drain_deadline_ms`
    /// by committing `MarkDraining` to the C0 membership cluster.
    pub fn cordon_worker(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_deadline_ms: u64,
    ) -> Result<WorkerRecord, AutoscalerError> {
        match &*self.backend {
            ClientBackend::InProcess { node } => node
                .mark_draining(worker_id, lease_term, drain_deadline_ms)
                .map_err(map_membership_error),
            ClientBackend::Tcp { .. } => self.execute_on_tcp_leader(|client| {
                client.mark_draining(worker_id, lease_term, drain_deadline_ms)
            }),
        }
    }

    /// Commit fast-path cloud-confirmed termination for `(worker_id, lease_term)` to C0,
    /// bypassing the monotonic lease TTL so scheduler shards evict the worker immediately.
    ///
    /// Enforces monotonic `lease_term` fencing: if the worker has already rejoined under
    /// a strictly higher `LeaseTerm`, rejects the stale termination request without
    /// terminating the replacement session.
    pub fn confirm_terminated(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, AutoscalerError> {
        if lease_term.0 > 0 {
            let workers = self.list_all_workers(true)?;
            if let Some(existing) = workers.iter().find(|w| w.worker_id == worker_id)
                && existing.lease_term > lease_term
            {
                return Err(AutoscalerError::Drain(format!(
                    "refusing stale cloud termination for worker {worker_id}: current lease_term={} > requested={}",
                    existing.lease_term.0, lease_term.0
                )));
            }
        }
        match &*self.backend {
            ClientBackend::InProcess { node } => node
                .mark_cloud_terminated(worker_id)
                .map_err(map_membership_error),
            ClientBackend::Tcp { .. } => {
                self.execute_on_tcp_leader(|client| client.mark_cloud_terminated(worker_id))
            }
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
                thread::sleep(*retry_backoff);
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
            let mut saw_not_leader = false;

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
                        saw_not_leader = true;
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
                let delay = if saw_not_leader {
                    *retry_backoff
                } else {
                    retry_backoff
                        .saturating_mul(2)
                        .min(Duration::from_millis(100))
                };
                thread::sleep(delay);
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
        self.rebalance_cordon_duration_ms = duration_ms.max(1);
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
        // Commit C0 draining state first so all subscribed scheduler shards block new
        // placements on `worker_id` immediately.
        self.membership
            .cordon_worker(worker_id, lease_term, drain_until_unix_ms)?;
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
                    "cannot apply rebalance cordon: worker {worker_id} not found in membership"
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

/// Convert a C0 [`WorkerRecord`] into a [`WorkerDrainTarget`] for [`crate::DrainOrchestrator`].
pub fn worker_record_to_drain_target(
    rec: &WorkerRecord,
    shape_class: ShapeClassId,
    free_cpu_millis: u32,
    free_memory_mib: u32,
    active_jobs: u32,
) -> WorkerDrainTarget {
    WorkerDrainTarget {
        worker_id: rec.worker_id,
        shape_class,
        hardware: None,
        locality: Locality::new(
            rec.locality.region_id.clone(),
            rec.locality.az_id.clone(),
            rec.locality.vpc_id.clone(),
        ),
        probe: rec.probe.clone(),
        draining: rec.status.is_draining() || rec.status.is_departed(),
        rebalance_cordoned: false,
        free_cpu_millis,
        free_memory_mib,
        active_jobs,
        available_warden_builds: Vec::new(),
    }
}

/// Translate a live C0 [`MembershipEvent`] into a rollout-controller [`WorkerEvent`]
/// when the transition represents spot churn or cloud termination.
pub fn membership_event_to_rollout_event(ev: &MembershipEvent) -> Option<WorkerEvent> {
    match ev {
        MembershipEvent::WorkerDraining {
            worker_id,
            drain_until_ms,
            ..
        } => Some(WorkerEvent::SpotReclaimNotice {
            worker_id: *worker_id,
            deadline_unix_ms: *drain_until_ms,
        }),
        MembershipEvent::WorkerDeparted {
            worker_id,
            reason: DepartureReason::CloudTerminated,
            ..
        } => Some(WorkerEvent::CloudInstanceTerminated {
            worker_id: *worker_id,
            instance_id: CloudInstanceId::new(format!("worker-{worker_id}")),
        }),
        MembershipEvent::WorkerJoined(_)
        | MembershipEvent::WorkerDeparted { .. }
        | MembershipEvent::GroupReplicasUpdated { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_infra_membership::{
        Locality as MembershipLocality, MembershipConfig, MembershipServer, WorkerStatus,
    };
    use rvisor_protocol::{HostArch, HostProbe, JoinRequest, PROTOCOL_VERSION};
    use std::time::Instant;

    #[derive(Default)]
    struct NoopDrainInner {
        cordoned: Vec<(WorkerId, LeaseTerm, u64)>,
    }

    impl DrainBackend for NoopDrainInner {
        fn cordon_and_flush(
            &mut self,
            worker_id: WorkerId,
            lease_term: LeaseTerm,
            drain_until_unix_ms: u64,
        ) -> Result<CordonAck, AutoscalerError> {
            self.cordoned
                .push((worker_id, lease_term, drain_until_unix_ms));
            Ok(CordonAck {
                accepted: true,
                flushed_exits: 0,
            })
        }

        fn apply_rebalance_cordon(
            &mut self,
            _worker_id: WorkerId,
            _new_pass_interval_ms: u64,
        ) -> Result<(), AutoscalerError> {
            Ok(())
        }

        fn notify_maintenance(
            &mut self,
            _worker_id: WorkerId,
            _job_id: JobId,
            _notice: &MaintenanceNotice,
        ) -> Result<(), AutoscalerError> {
            Ok(())
        }

        fn stop_and_upload_snapshot(
            &mut self,
            _source_worker: WorkerId,
            _job: &HostedJob,
            _cutoff_unix_ms: u64,
            _now_unix_ms: u64,
        ) -> Result<SnapshotUploadOutcome, AutoscalerError> {
            Ok(SnapshotUploadOutcome::Committed {
                manifest: BlobId::ZERO,
                duration_ms: 1,
                bytes_uploaded: 0,
            })
        }

        fn commit_and_resume(
            &mut self,
            _job: &HostedJob,
            _target_worker: WorkerId,
            _new_epoch: PlacementEpoch,
            _manifest: BlobId,
        ) -> Result<(), AutoscalerError> {
            Ok(())
        }

        fn record_stopped_with_snapshot(
            &mut self,
            _job: &HostedJob,
            _manifest: BlobId,
        ) -> Result<(), AutoscalerError> {
            Ok(())
        }

        fn terminate_job(
            &mut self,
            _source_worker: WorkerId,
            _job: &HostedJob,
        ) -> Result<(), AutoscalerError> {
            Ok(())
        }
    }

    #[test]
    fn tcp_autoscaler_client_cordons_subscribes_and_confirms_termination() {
        use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};

        let bound = MembershipNode::bind_ephemeral().expect("bind raft");
        let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
        let node = Arc::new(
            MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
                .expect("spawn membership"),
        );
        let dl = Instant::now() + Duration::from_secs(5);
        while !node.is_leader() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(node.is_leader());

        let server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind server");
        let addr = server.local_addr();

        let join = node
            .join_with_locality(
                JoinRequest {
                    min_protocol_version: PROTOCOL_VERSION,
                    max_protocol_version: PROTOCOL_VERSION,
                    identity: "spot-w1".into(),
                    listen_addr: "127.0.0.1:41001".into(),
                    probe: HostProbe {
                        arch: HostArch::X86_64,
                        cpu_feature_fingerprint: [1; 32],
                        total_memory_mib: 8192,
                        total_cpu_millis: 4000,
                        has_kvm: true,
                        reclaimable: true,
                        reclaim_notice_ms: 120_000,
                        gpu_count: 0,
                        kernel_major: 6,
                        kernel_minor: 18,
                        page_size_bytes: 4096,
                        user_va_bits: 47,
                        warden_build_digest: [0xAA; 32],
                    },
                },
                MembershipLocality::new("us-east-1", "us-east-1a", "vpc-1"),
            )
            .expect("join worker");

        let client = MembershipAutoscalerClient::new(vec![addr]).expect("client");
        let mut events = client.subscribe_events().expect("subscribe");
        let workers = client.list_workers().expect("list workers");
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].worker_id, join.record.worker_id);

        let mut backend = MembershipDrainBackend::new(client.clone(), NoopDrainInner::default());
        let ack = backend
            .cordon_and_flush(join.record.worker_id, join.record.lease_term, 120_000)
            .expect("cordon_and_flush");
        assert!(ack.accepted);

        let ev1 = events
            .recv_timeout(Duration::from_secs(2))
            .expect("receive draining event");
        assert!(matches!(
            ev1,
            MembershipEvent::WorkerDraining { worker_id, .. } if worker_id == join.record.worker_id
        ));

        let term_rec = backend
            .confirm_worker_terminated(join.record.worker_id, join.record.lease_term)
            .expect("confirm_terminated");
        assert_eq!(
            term_rec.status,
            WorkerStatus::Departed {
                reason: DepartureReason::CloudTerminated
            }
        );

        let ev2 = events
            .recv_timeout(Duration::from_secs(2))
            .expect("receive departed event");
        assert!(matches!(
            ev2,
            MembershipEvent::WorkerDeparted {
                worker_id,
                reason: DepartureReason::CloudTerminated,
                ..
            } if worker_id == join.record.worker_id
        ));
        assert!(client.list_workers().expect("list after term").is_empty());

        events.close();
        server.shutdown();
        node.shutdown();
    }
}
