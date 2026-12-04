//! Replicated [`MembershipNode`] wrapping C1's [`RaftNode<MembershipStateMachine>`]
//! with 1-RTT `join`, immediate subscriber push, monotonic lease-expiry sweep,
//! and group-to-replica-set directory management.

use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog,
};
use rvisor_protocol::{JoinRequest, LeaderTerm, LeaseTerm, WorkerId, negotiate_protocol_version};

use crate::error::MembershipError;
use crate::events::{EventHub, EventSubscription};
use crate::state_machine::{
    MembershipCommand, MembershipStateMachine, decode_empty_ok_reply, decode_expire_reply,
    decode_join_reply, decode_region_status_reply, decode_renew_reply, decode_worker_record_reply,
    validate_replicas,
};
use crate::types::{
    DepartureReason, GroupId, JoinOutcome, Locality, MembershipConfig, RegionState,
    RegionStatusRecord, RenewLeaseOutcome, ReplicaEndpoint, WorkerRecord, validate_region_id,
    validate_region_reason, validate_tunnel_addr,
};

/// Replicated worker membership service replica backed by Multi-Raft.
pub struct MembershipNode {
    config: MembershipConfig,
    node: Arc<RaftNode<MembershipStateMachine>>,
    events: Arc<EventHub>,
    stop: Arc<AtomicBool>,
    sweep_wake: Arc<(Mutex<bool>, Condvar)>,
    sweep_thread: Mutex<Option<JoinHandle<()>>>,
}

impl MembershipNode {
    /// Pre-bind an ephemeral loopback TCP listener (`127.0.0.1:0`) for a Raft peer.
    pub fn bind_ephemeral() -> Result<BoundRaftNode<MembershipStateMachine>, MembershipError> {
        BoundRaftNode::bind_ephemeral().map_err(MembershipError::from)
    }

    /// Pre-bind a specific socket address (port `0` selects an ephemeral port).
    pub fn bind(
        addr: SocketAddr,
    ) -> Result<BoundRaftNode<MembershipStateMachine>, MembershipError> {
        BoundRaftNode::bind(addr).map_err(MembershipError::from)
    }

    /// Spawn a replicated [`MembershipNode`] replica with `config`, `raft_config`,
    /// and an optional pre-bound Raft peer listener.
    pub fn spawn(
        config: MembershipConfig,
        raft_config: RaftConfig,
        bound: Option<BoundRaftNode<MembershipStateMachine>>,
    ) -> Result<Self, MembershipError> {
        config.validate()?;
        let events = Arc::new(EventHub::new());
        let sm = MembershipStateMachine::new(Arc::clone(&events));
        let node = Arc::new(RaftNode::spawn(raft_config, sm, bound)?);
        let stop = Arc::new(AtomicBool::new(false));
        let sweep_wake = Arc::new((Mutex::new(false), Condvar::new()));

        let sweep_node = Arc::clone(&node);
        let sweep_stop = Arc::clone(&stop);
        let sweep_wake_bg = Arc::clone(&sweep_wake);
        let sweep_interval = config.sweep_interval;

        let sweep_handle = thread::spawn(move || {
            lease_sweep_loop(sweep_node, sweep_stop, sweep_wake_bg, sweep_interval);
        });

        Ok(Self {
            config,
            node,
            events,
            stop,
            sweep_wake,
            sweep_thread: Mutex::new(Some(sweep_handle)),
        })
    }

    pub fn config(&self) -> &MembershipConfig {
        &self.config
    }

    pub fn raft_node(&self) -> &RaftNode<MembershipStateMachine> {
        &self.node
    }

    pub fn node_id(&self) -> NodeId {
        self.node.node_id()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.node.local_addr()
    }

    pub fn is_leader(&self) -> bool {
        self.node.is_leader()
    }

    pub fn leader_id(&self) -> Option<NodeId> {
        self.node.leader_id()
    }

    pub fn leader_term(&self) -> LeaderTerm {
        self.node.leader_term()
    }

    pub fn commit_index(&self) -> u64 {
        self.node.commit_index()
    }

    pub fn applied_index(&self) -> u64 {
        self.node.applied_index()
    }

    pub fn snapshot_index(&self) -> u64 {
        self.node.snapshot_index()
    }

    pub fn set_partitioned(&self, isolated: bool) {
        self.node.set_partitioned(isolated);
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.node.is_stopped()
    }

    /// Register a live subscriber that receives [`crate::MembershipEvent`]s immediately
    /// upon Raft apply (including instant `WorkerJoined` pushes to scheduler shards).
    pub fn subscribe(&self) -> EventSubscription {
        self.events.subscribe()
    }

    /// Register a live subscriber with a custom bounded queue capacity.
    pub fn subscribe_with_capacity(&self, capacity: usize) -> EventSubscription {
        self.events.subscribe_with_capacity(capacity)
    }

    /// Number of currently active local + remote event subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.events.subscriber_count()
    }

    /// Atomically read `(workers, last_event_seq)` on the Raft actor thread so a
    /// subscriber registered immediately before this call can drop all queued events
    /// with `seq <= last_event_seq` for an exact, race-free snapshot-to-stream handoff.
    pub fn snapshot_workers_with_event_seq(
        &self,
        include_departed: bool,
    ) -> Result<(Vec<WorkerRecord>, u64), MembershipError> {
        self.node
            .query_state(move |sm| (sm.list_workers(include_departed), sm.last_event_seq()))
            .map_err(MembershipError::from)
    }

    /// Register a departure hook invoked immediately whenever a worker departs
    /// (lease expiration, cloud termination, or drain completion), satisfying
    /// `rvisor-worker-switch` / `rvisor-infra-edge` `on_worker_departed` cache eviction.
    pub fn on_worker_departed<F>(&self, hook: F) -> u64
    where
        F: Fn(WorkerId, LeaseTerm, DepartureReason) + Send + Sync + 'static,
    {
        self.events.register_departure_hook(hook)
    }

    /// Remove a previously registered departure hook.
    pub fn unregister_departure_hook(&self, hook_id: u64) -> bool {
        self.events.unregister_departure_hook(hook_id)
    }

    /// Commit a 1-RTT worker `join` using this node's configured default locality.
    ///
    /// Commits through Raft and immediately broadcasts `MembershipEvent::WorkerJoined`
    /// to all registered subscribers without waiting for any telemetry interval.
    pub fn join(&self, request: JoinRequest) -> Result<JoinOutcome, MembershipError> {
        self.join_with_locality(request, self.config.default_locality.clone())
    }

    /// Commit a 1-RTT worker `join` with explicit worker [`Locality`].
    pub fn join_with_locality(
        &self,
        request: JoinRequest,
        locality: Locality,
    ) -> Result<JoinOutcome, MembershipError> {
        self.ensure_leader_before_propose()?;
        let payload = self.encode_join_cmd(request, locality)?;
        let receipt = self.node.propose(payload)?;
        decode_join_reply(receipt.index, receipt.term, &receipt.response)
    }

    /// Commit a batch of concurrent worker joins in a single Raft batch proposal
    /// (designed for post-reclaim-wave join bursts).
    pub fn join_batch(
        &self,
        requests: Vec<(JoinRequest, Locality)>,
    ) -> Result<Vec<JoinOutcome>, MembershipError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_leader_before_propose()?;
        let mut payloads = Vec::with_capacity(requests.len());
        for (req, loc) in requests {
            payloads.push(self.encode_join_cmd(req, loc)?);
        }
        let receipts = self.node.propose_batch(payloads)?;
        let mut outcomes = Vec::with_capacity(receipts.len());
        for receipt in receipts {
            outcomes.push(decode_join_reply(
                receipt.index,
                receipt.term,
                &receipt.response,
            )?);
        }
        Ok(outcomes)
    }

    fn ensure_leader_before_propose(&self) -> Result<(), MembershipError> {
        if !self.node.is_leader() {
            return Err(MembershipError::NotLeader {
                leader_hint: self.node.leader_id(),
                current_term: self.node.leader_term(),
            });
        }
        Ok(())
    }

    fn encode_join_cmd(
        &self,
        request: JoinRequest,
        locality: Locality,
    ) -> Result<Vec<u8>, MembershipError> {
        let Some(negotiated_protocol_version) =
            negotiate_protocol_version(request.min_protocol_version, request.max_protocol_version)
        else {
            return Err(MembershipError::IncompatibleProtocolVersion {
                min: request.min_protocol_version,
                max: request.max_protocol_version,
            });
        };
        if let Err(msg) = validate_tunnel_addr(&request.tunnel_addr) {
            return Err(MembershipError::InvalidRequest(msg.into()));
        }
        let tunnel_key = generate_tunnel_key()?;
        MembershipCommand::Join {
            negotiated_protocol_version,
            identity: request.identity,
            listen_addr: request.listen_addr,
            tunnel_addr: request.tunnel_addr,
            probe: request.probe,
            locality,
            lease_duration_ms: self.config.lease_duration_ms,
            fence_margin_ms: self.config.fence_margin_ms,
            tunnel_key,
            telemetry_interval_ms: self.config.telemetry_interval_ms,
        }
        .encode()
    }

    /// Renew a worker's monotonic lease under `current_lease_term`, optionally
    /// transitioning the worker into draining-until-T (`draining = true`).
    pub fn renew_lease(
        &self,
        worker_id: WorkerId,
        current_lease_term: LeaseTerm,
        draining: bool,
        drain_until_ms: u64,
    ) -> Result<RenewLeaseOutcome, MembershipError> {
        let payload = MembershipCommand::RenewLease {
            worker_id,
            lease_term: current_lease_term,
            draining,
            drain_until_ms,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_renew_reply(receipt.index, receipt.term, &receipt.response)
    }

    /// Cordon a worker as `"draining until T"` (`drain_until_ms` monotonic milliseconds).
    pub fn mark_draining(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_ms: u64,
    ) -> Result<WorkerRecord, MembershipError> {
        let payload = MembershipCommand::MarkDraining {
            worker_id,
            lease_term,
            drain_until_ms,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_worker_record_reply(&receipt.response)
    }

    /// Ops-cordon a worker (`Active -> Cordoned`): stops new placements while leaving
    /// existing jobs undisturbed and without triggering autoscaler drain or termination.
    pub fn mark_cordoned(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        let payload = MembershipCommand::MarkCordoned {
            worker_id,
            lease_term,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_worker_record_reply(&receipt.response)
    }

    /// Uncordon an ops-cordoned worker (`Cordoned -> Active`) without requiring a rejoin.
    pub fn uncordon_worker(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        let payload = MembershipCommand::UncordonWorker {
            worker_id,
            lease_term,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_worker_record_reply(&receipt.response)
    }

    /// Fast-path departure bypassing lease expiration when AWS/cloud confirms
    /// the instance has been terminated. Emits `WorkerDeparted` immediately.
    pub fn mark_cloud_terminated(
        &self,
        worker_id: WorkerId,
    ) -> Result<WorkerRecord, MembershipError> {
        self.mark_cloud_terminated_inner(worker_id, None)
    }

    /// Atomically fence fast-path cloud-confirmed termination on exact
    /// `expected_lease_term` inside the Raft state machine.
    ///
    /// Rejects stale lower terms (for example, after a concurrent rejoin bumped
    /// `lease_term`) and bogus higher terms with [`MembershipError::StaleLeaseTerm`]
    /// without mutating state or emitting `WorkerDeparted`.
    pub fn mark_cloud_terminated_fenced(
        &self,
        worker_id: WorkerId,
        expected_lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        self.mark_cloud_terminated_inner(worker_id, Some(expected_lease_term))
    }

    fn mark_cloud_terminated_inner(
        &self,
        worker_id: WorkerId,
        expected_lease_term: Option<LeaseTerm>,
    ) -> Result<WorkerRecord, MembershipError> {
        let payload = MembershipCommand::MarkCloudTerminated {
            worker_id,
            expected_lease_term,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_worker_record_reply(&receipt.response)
    }

    /// Mark a draining worker as cleanly departed once evacuation finishes.
    pub fn mark_drain_completed(
        &self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
    ) -> Result<WorkerRecord, MembershipError> {
        let payload = MembershipCommand::MarkDrainCompleted {
            worker_id,
            lease_term,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_worker_record_reply(&receipt.response)
    }

    /// Perform one immediate monotonic lease-expiry sweep on the leader,
    /// returning the number of workers transitioned to `Departed { LeaseExpired }`.
    pub fn sweep_expired_leases_once(&self) -> Result<u32, MembershipError> {
        let mut confirmed_term = None;
        sweep_once_checked(&self.node, &mut confirmed_term)
    }

    /// Linearizable read (`ReadIndex`) listing workers in deterministic `WorkerId` order.
    pub fn list_workers(
        &self,
        include_departed: bool,
    ) -> Result<Vec<WorkerRecord>, MembershipError> {
        self.node
            .linearizable_query(move |sm| sm.list_workers(include_departed))
            .map_err(MembershipError::from)
    }

    /// Non-linearizable local read of this replica's applied worker table.
    pub fn list_workers_local(
        &self,
        include_departed: bool,
    ) -> Result<Vec<WorkerRecord>, MembershipError> {
        self.node
            .query_state(move |sm| sm.list_workers(include_departed))
            .map_err(MembershipError::from)
    }

    /// Linearizable lookup of a single worker by [`WorkerId`].
    pub fn get_worker(&self, worker_id: WorkerId) -> Result<Option<WorkerRecord>, MembershipError> {
        self.node
            .linearizable_query(move |sm| sm.get_worker(worker_id).cloned())
            .map_err(MembershipError::from)
    }

    /// Local lookup of a single worker on this replica without requiring leadership.
    pub fn get_worker_local(
        &self,
        worker_id: WorkerId,
    ) -> Result<Option<WorkerRecord>, MembershipError> {
        self.node
            .query_state(move |sm| sm.get_worker(worker_id).cloned())
            .map_err(MembershipError::from)
    }

    /// Linearizable lookup of the replica set for consensus group `group_id`.
    pub fn get_group_replicas(
        &self,
        group_id: GroupId,
    ) -> Result<Option<Vec<ReplicaEndpoint>>, MembershipError> {
        self.node
            .linearizable_query(move |sm| sm.get_group_replicas(group_id).map(<[_]>::to_vec))
            .map_err(MembershipError::from)
    }

    /// Local lookup of the replica set for `group_id` on this replica.
    pub fn get_group_replicas_local(
        &self,
        group_id: GroupId,
    ) -> Result<Option<Vec<ReplicaEndpoint>>, MembershipError> {
        self.node
            .query_state(move |sm| sm.get_group_replicas(group_id).map(<[_]>::to_vec))
            .map_err(MembershipError::from)
    }

    /// Linearizable list of all group-to-replica-set entries in deterministic order.
    pub fn list_groups(&self) -> Result<Vec<(GroupId, Vec<ReplicaEndpoint>)>, MembershipError> {
        self.node
            .linearizable_query(MembershipStateMachine::list_groups)
            .map_err(MembershipError::from)
    }

    /// Local list of all group-to-replica-set entries on this replica.
    pub fn list_groups_local(
        &self,
    ) -> Result<Vec<(GroupId, Vec<ReplicaEndpoint>)>, MembershipError> {
        self.node
            .query_state(MembershipStateMachine::list_groups)
            .map_err(MembershipError::from)
    }

    /// Replicate an update to the group-to-replica-set directory used for shard
    /// discovery and planned cross-region evacuation.
    ///
    /// Passing an empty `replicas` vector removes the directory entry for `group_id`.
    pub fn set_group_replicas(
        &self,
        group_id: GroupId,
        replicas: Vec<ReplicaEndpoint>,
    ) -> Result<u64, MembershipError> {
        if let Err(msg) = validate_replicas(&replicas) {
            return Err(MembershipError::InvalidRequest(msg.into()));
        }
        let payload = MembershipCommand::SetGroupReplicas { group_id, replicas }.encode()?;
        let receipt = self.node.propose(payload)?;
        decode_empty_ok_reply(&receipt.response)?;
        Ok(receipt.index)
    }

    /// Linearizable check for whether `region_id` has zero non-departed workers and
    /// zero consensus group replicas (verifying region evacuation completeness).
    pub fn is_region_empty(&self, region_id: impl Into<String>) -> Result<bool, MembershipError> {
        let region = region_id.into();
        self.node
            .linearizable_query(move |sm| sm.is_region_empty(&region))
            .map_err(MembershipError::from)
    }

    /// Replicate a regional health / blackout status transition through Raft and
    /// immediately broadcast [`crate::MembershipEvent::RegionStatusChanged`] to all
    /// subscribed edges, API servers, and autoscalers.
    ///
    /// First registration for an unknown `region_id` accepts any [`RegionState`] at
    /// `epoch = 1`. Subsequent transitions must satisfy [`RegionState::can_transition_to`]
    /// (so `Blackout -> Healthy` is always gated through `Recovering`). Passing
    /// `expected_epoch = Some(e)` performs optimistic CAS fencing against the region's
    /// current epoch (`0` when absent).
    pub fn update_region_status(
        &self,
        region_id: impl Into<String>,
        state: RegionState,
        expected_epoch: Option<u64>,
        updated_at_unix_ms: u64,
        reason: impl Into<String>,
    ) -> Result<RegionStatusRecord, MembershipError> {
        let region_id = region_id.into();
        let reason = reason.into();
        if let Err(msg) = validate_region_id(&region_id) {
            return Err(MembershipError::InvalidRequest(msg.into()));
        }
        if let Err(msg) = validate_region_reason(&reason) {
            return Err(MembershipError::InvalidRequest(msg.into()));
        }
        let payload = MembershipCommand::UpdateRegionStatus {
            region_id,
            state,
            expected_epoch,
            updated_at_unix_ms,
            reason,
        }
        .encode()?;
        let receipt = self.node.propose(payload)?;
        decode_region_status_reply(&receipt.response)
    }

    /// Linearizable lookup of the replicated health / blackout status for `region_id`.
    pub fn get_region_status(
        &self,
        region_id: &str,
    ) -> Result<Option<RegionStatusRecord>, MembershipError> {
        let region = region_id.to_owned();
        self.node
            .linearizable_query(move |sm| sm.get_region_status(&region).cloned())
            .map_err(MembershipError::from)
    }

    /// Local lookup of `region_id`'s applied health / blackout status without requiring leadership.
    pub fn get_region_status_local(
        &self,
        region_id: &str,
    ) -> Result<Option<RegionStatusRecord>, MembershipError> {
        let region = region_id.to_owned();
        self.node
            .query_state(move |sm| sm.get_region_status(&region).cloned())
            .map_err(MembershipError::from)
    }

    /// Linearizable list of all replicated region status records in deterministic `region_id` order.
    pub fn list_region_statuses(&self) -> Result<Vec<RegionStatusRecord>, MembershipError> {
        self.node
            .linearizable_query(MembershipStateMachine::list_region_statuses)
            .map_err(MembershipError::from)
    }

    /// Local list of all applied region status records on this replica without requiring leadership.
    pub fn list_region_statuses_local(&self) -> Result<Vec<RegionStatusRecord>, MembershipError> {
        self.node
            .query_state(MembershipStateMachine::list_region_statuses)
            .map_err(MembershipError::from)
    }

    /// Snapshot and compact this replica's Raft log up through its current `applied_index`.
    pub fn compact(&self) -> Result<(), MembershipError> {
        self.compact_up_to(u64::MAX)
    }

    /// Snapshot and compact this replica's Raft log up to `up_to_index`.
    pub fn compact_up_to(&self, up_to_index: u64) -> Result<(), MembershipError> {
        self.node
            .compact_up_to(up_to_index)
            .map_err(MembershipError::from)
    }

    pub fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, MembershipError> {
        self.node
            .add_learner(node_id, addr)
            .map_err(MembershipError::from)
    }

    pub fn promote_learner(&self, node_id: NodeId) -> Result<u64, MembershipError> {
        self.node
            .promote_learner(node_id)
            .map_err(MembershipError::from)
    }

    pub fn remove_voter(&self, node_id: NodeId) -> Result<u64, MembershipError> {
        self.node
            .remove_voter(node_id)
            .map_err(MembershipError::from)
    }

    pub fn wait_learner_caught_up(
        &self,
        learner_id: NodeId,
        target_index: u64,
        timeout: Duration,
    ) -> Result<(), MembershipError> {
        self.node
            .wait_learner_caught_up(learner_id, target_index, timeout)
            .map_err(MembershipError::from)
    }

    pub fn membership(&self) -> Result<ClusterConfig, MembershipError> {
        self.node.membership().map_err(MembershipError::from)
    }

    /// Gracefully shut down the lease-expiry sweep thread, event hub, and Raft node.
    pub fn shutdown(&self) {
        self.signal_stop();
        self.node.shutdown();
        self.join_sweep_thread();
    }

    /// Immediately hard-kill this replica (simulating crash failure in cluster tests).
    pub fn kill(&self) {
        self.signal_stop();
        self.node.kill();
        self.join_sweep_thread();
    }

    fn signal_stop(&self) {
        if self.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        self.events.close_all();
        let (lock, cv) = &*self.sweep_wake;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cv.notify_all();
    }

    fn join_sweep_thread(&self) {
        if let Some(handle) = self
            .sweep_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for MembershipNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn sweep_once_checked(
    node: &RaftNode<MembershipStateMachine>,
    confirmed_term: &mut Option<LeaderTerm>,
) -> Result<u32, MembershipError> {
    if !node.is_leader() {
        *confirmed_term = None;
        return Err(MembershipError::NotLeader {
            leader_hint: node.leader_id(),
            current_term: node.leader_term(),
        });
    }
    let term = node.leader_term();
    // Confirm leadership + current-term noop apply once per leader term via `ReadIndex`
    // so a newly elected leader never proposes redundant expirations on pre-noop local state.
    if *confirmed_term != Some(term) {
        node.read_index_with_timeout(Duration::from_secs(2))?;
        if !node.is_leader() || node.leader_term() != term {
            *confirmed_term = None;
            return Err(MembershipError::NotLeader {
                leader_hint: node.leader_id(),
                current_term: node.leader_term(),
            });
        }
        *confirmed_term = Some(term);
    }
    let now = Instant::now();
    let candidates = node.query_state(move |sm| sm.expired_leases(now))?;
    if candidates.is_empty() {
        return Ok(0);
    }
    let payload = MembershipCommand::ExpireLeases { candidates }.encode()?;
    let receipt = node.propose_with_timeout(payload, Some(term), Duration::from_secs(2))?;
    decode_expire_reply(&receipt.response)
}

fn lease_sweep_loop(
    node: Arc<RaftNode<MembershipStateMachine>>,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    interval: Duration,
) {
    let (lock, cv) = &*wake;
    let mut confirmed_term: Option<LeaderTerm> = None;
    loop {
        if stop.load(Ordering::Acquire) || node.is_stopped() {
            break;
        }
        if node.is_leader() {
            let _ = sweep_once_checked(&node, &mut confirmed_term);
        } else {
            confirmed_term = None;
        }
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard || stop.load(Ordering::Acquire) {
            break;
        }
        let _ = cv
            .wait_timeout(guard, interval)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// Read 32 bytes of cryptographic entropy from `/dev/urandom`, failing closed
/// if the OS entropy source cannot be opened or read.
fn generate_tunnel_key() -> Result<[u8; 32], MembershipError> {
    let mut key = [0u8; 32];
    let mut urandom = File::open("/dev/urandom")
        .map_err(|e| MembershipError::EntropyUnavailable(e.to_string()))?;
    urandom
        .read_exact(&mut key)
        .map_err(|e| MembershipError::EntropyUnavailable(e.to_string()))?;
    Ok(key)
}
