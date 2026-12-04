//! Multi-Raft consensus binding (`RaftDataLog` + `DataRaftStateMachine`) integrating
//! `rvisor-infra-data` onto `rvisor_infra_log::raft`.
//!
//! - [`DataRaftStateMachine`] implements [`rvisor_infra_log::raft::StateMachine`] over a
//!   deterministic in-memory [`DataService`] replica, supporting full log compaction and
//!   `InstallSnapshot` state transfer across all 7 data primitives (`Ring`, `Queue`, `Dict`,
//!   `Counter`, `Lock`/`RLock`/`RWLock` backed by `rvisor_lease::LeaseEngine`, and `Future`).
//! - [`RaftDataLog`] adapts any [`rvisor_infra_log::raft::ReplicatedLog`] into [`DataLog`],
//!   mapping `RaftError::NotLeader` / `StaleLeaderTerm` into [`DataError::NotLeader`] with
//!   optional peer-address resolution.

mod state_machine;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod undecodable;

pub use state_machine::DataRaftStateMachine;
pub(crate) use state_machine::Stopped;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use rvisor_infra_log::raft::{
    MAX_PROPOSAL_BYTES, NodeId, PendingProposal, RaftError, RaftNode, ReplicatedLog, StateMachine,
};
use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::log::{DataLog, DataLogEntry, UnresolvedSync};
use crate::service::{DataService, WalApplyError, wal_decode_message};

type StateCheck = Box<dyn Fn(bool) -> Result<(), DataError> + Send + Sync>;
type SnapshotProvider = Box<dyn Fn() -> Result<(u64, Vec<u8>), DataError> + Send + Sync>;
type CompactionStatusProvider = Box<dyn Fn() -> (u64, u64, u64) + Send + Sync>;
type EstimatedSnapshotBytesProvider = Box<dyn Fn() -> Option<u64> + Send + Sync>;

/// Consensus-backed [`DataLog`] adapter bridging any [`rvisor_infra_log::raft::ReplicatedLog`]
/// (such as a 3- or 5-node `RaftNode<DataRaftStateMachine>` cluster) directly into
/// [`DataService`].
///
/// Maps `RaftError::NotLeader` and `RaftError::StaleLeaderTerm` into [`DataError::NotLeader`]
/// using the optional `peer_addrs` lookup table (falling back to `"node-<id>"` when no client
/// service address is registered for the leader hint).
pub struct RaftDataLog<L: ReplicatedLog + ?Sized> {
    log: Arc<L>,
    peer_addrs: RwLock<HashMap<NodeId, String>>,
    snapshot_provider: Option<SnapshotProvider>,
    state_check: Option<StateCheck>,
    compaction_status_provider: Option<CompactionStatusProvider>,
    estimated_snapshot_bytes_provider: Option<EstimatedSnapshotBytesProvider>,
    proposal_timeout: Duration,
    next_pending_token: AtomicU64,
    pending_proposals: Mutex<HashMap<u64, PendingProposal>>,
    /// Synchronous proposals (`append` / `append_for_term`) whose wait timed out in the current
    /// term; `quorum_barrier` waits for them to resolve before same-term recovery marks the
    /// leader synced again.
    unresolved_sync_proposals: Mutex<Vec<(LeaderTerm, PendingProposal)>>,
    has_unresolved_sync: AtomicBool,
}

impl<L: ReplicatedLog + ?Sized> std::fmt::Debug for RaftDataLog<L> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RaftDataLog")
            .field("node_id", &self.log.node_id())
            .field("is_leader", &self.log.is_leader())
            .field("leader_id", &self.log.leader_id())
            .field("leader_term", &self.log.leader_term())
            .field("last_index", &self.log.last_index())
            .field("has_snapshot_provider", &self.snapshot_provider.is_some())
            .finish()
    }
}

impl<L: ReplicatedLog + ?Sized> RaftDataLog<L> {
    /// Wrap any [`ReplicatedLog`] replica as a [`DataLog`].
    /// A node running [`DataRaftStateMachine`] must use [`RaftDataLog::from_node`].
    /// The generic log cannot report a stopped state machine.
    pub fn new(log: Arc<L>) -> Self {
        Self {
            log,
            peer_addrs: RwLock::new(HashMap::new()),
            snapshot_provider: None,
            state_check: None,
            compaction_status_provider: None,
            estimated_snapshot_bytes_provider: None,
            proposal_timeout: crate::log::DEFAULT_PROPOSAL_TIMEOUT,
            next_pending_token: AtomicU64::new(1),
            pending_proposals: Mutex::new(HashMap::new()),
            unresolved_sync_proposals: Mutex::new(Vec::new()),
            has_unresolved_sync: AtomicBool::new(false),
        }
    }

    /// Refuse an entry the log would refuse for its size. Here the refusal is definite; the
    /// log's own `RaftError::Wire` is not, because a node also stops with it after entries were
    /// appended, and so it stays an unknown outcome in [`Self::map_propose_error`].
    fn check_entry_len(len: usize) -> Result<(), DataError> {
        if len > MAX_PROPOSAL_BYTES {
            return Err(DataError::InvalidArgument(format!(
                "a log entry of {len} bytes exceeds the limit of {MAX_PROPOSAL_BYTES}"
            )));
        }
        Ok(())
    }

    fn submit_pending(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<u64, DataError> {
        self.check_leader()?;
        payloads
            .iter()
            .try_for_each(|p| Self::check_entry_len(p.len()))?;
        // A caller with no term of its own is pinned to the term at this moment, which still
        // refuses it if leadership changes before the actor takes the submission.
        let term = expected_term.unwrap_or_else(|| self.log.leader_term());
        let pending = self
            .log
            .submit_batch_unless_refused_since(payloads, term, unless_refused_since)
            .map_err(|e| self.map_propose_error(e))?;
        let tok = self.next_pending_token.fetch_add(1, Ordering::Relaxed);
        self.pending_proposals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tok, pending);
        Ok(tok)
    }

    /// Use the node's configured proposal wait as the budget for a wait under an object gate.
    pub fn with_proposal_timeout(mut self, timeout: Duration) -> Self {
        self.proposal_timeout = timeout;
        self
    }

    /// Attach a `NodeId -> client service address` lookup table used to populate
    /// [`DataError::NotLeader::leader_addr`] hints.
    pub fn with_peer_addrs(self, peer_addrs: HashMap<NodeId, String>) -> Self {
        *self.peer_addrs.write().unwrap_or_else(|e| e.into_inner()) = peer_addrs;
        self
    }

    /// Register or update a single peer's client service address hint.
    pub fn set_peer_addr(&self, node_id: NodeId, addr: String) {
        self.peer_addrs
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node_id, addr);
    }

    /// Borrow the underlying [`ReplicatedLog`] handle.
    pub fn inner(&self) -> &Arc<L> {
        &self.log
    }

    /// Execute a linearizable Raft `ReadIndex` barrier on this replica.
    pub fn read_index(&self) -> Result<u64, DataError> {
        self.log.read_index().map_err(|e| self.map_raft_error(e))
    }

    pub fn is_leader(&self) -> bool {
        self.log.is_leader()
    }

    /// `true` while this leader holds a valid sound leader lease for linearizable local reads.
    pub fn has_lease(&self) -> bool {
        self.log.has_lease()
    }

    pub fn leader_id(&self) -> Option<NodeId> {
        self.log.leader_id()
    }

    pub fn node_id(&self) -> NodeId {
        self.log.node_id()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.log.local_addr()
    }

    pub fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, DataError> {
        self.log
            .add_learner(node_id, addr)
            .map_err(|e| self.map_raft_error(e))
    }

    pub fn promote_learner(&self, node_id: NodeId) -> Result<u64, DataError> {
        self.log
            .promote_learner(node_id)
            .map_err(|e| self.map_raft_error(e))
    }

    pub fn remove_voter(&self, node_id: NodeId) -> Result<u64, DataError> {
        self.log
            .remove_voter(node_id)
            .map_err(|e| self.map_raft_error(e))
    }

    pub fn shutdown(&self) {
        self.log.shutdown();
    }

    pub fn kill(&self) {
        self.log.kill();
    }

    fn check_state_and_transfer(&self) -> Result<(), DataError> {
        self.state_check
            .as_ref()
            .map_or(Ok(()), |check| check(true))
    }

    fn resolve_leader_addr(&self, leader_hint: Option<NodeId>) -> String {
        let Some(id) = leader_hint else {
            return String::new();
        };
        if let Some(addr) = self
            .peer_addrs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
        {
            return addr.clone();
        }
        format!("node-{id}")
    }

    fn not_leader_error(&self, leader_hint: Option<NodeId>, current_term: LeaderTerm) -> DataError {
        let leader_addr = self.resolve_leader_addr(leader_hint);
        DataError::NotLeader {
            leader_addr,
            msg: format!(
                "replica {} is not Raft leader (term={}, hint={leader_hint:?})",
                self.log.node_id(),
                current_term.0
            ),
        }
    }

    /// Map a `RaftNode::propose` / `propose_batch` error to [`DataError`].
    ///
    /// Clean pre-append rejections (`NotLeader`, `StaleLeaderTerm`, `InvalidConfig`,
    /// `ConfChangeInProgress`) are guaranteed not to be in the Raft log and delegate to
    /// [`Self::map_raft_error`] (so followers redirect clients with [`DataError::NotLeader`]).
    /// `OutcomeUnknown`, `Timeout`, `NodeStopped`, `Io`, `Wire` and any other uncertain error
    /// stay an ambiguous [`DataError::Timeout`] so callers never falsely assume a write did not
    /// commit. An entry over the size limit never gets here ([`Self::check_entry_len`]).
    pub(crate) fn map_propose_error(&self, err: RaftError) -> DataError {
        match err {
            RaftError::NotLeader { .. }
            | RaftError::StaleLeaderTerm { .. }
            | RaftError::InvalidConfig(_)
            | RaftError::ConfChangeInProgress => self.map_raft_error(err),
            RaftError::StateMachineStopped(_) => match self.check_state_and_transfer() {
                Err(stop) => DataError::Timeout(format!("proposal outcome unknown: {stop}")),
                Ok(()) => DataError::Timeout(format!("proposal outcome unknown: {err}")),
            },
            other => DataError::Timeout(format!("proposal outcome unknown: {other}")),
        }
    }

    pub(crate) fn map_raft_error(&self, err: RaftError) -> DataError {
        match err {
            RaftError::NotLeader {
                leader_hint,
                current_term,
            } => self.not_leader_error(leader_hint, current_term),
            RaftError::StaleLeaderTerm { expected, actual } => DataError::NotLeader {
                leader_addr: self.resolve_leader_addr(self.log.leader_id()),
                msg: format!(
                    "stale Raft leader term (expected={}, actual={})",
                    expected.0, actual.0
                ),
            },
            RaftError::Timeout | RaftError::OutcomeUnknown { .. } => {
                DataError::Timeout(err.to_string())
            }
            RaftError::NodeStopped => DataError::Draining(err.to_string()),
            RaftError::InvalidConfig(msg) => DataError::InvalidArgument(msg),
            RaftError::Io(msg) => DataError::Io(msg),
            RaftError::StateMachineStopped(_) => match self.check_state_and_transfer() {
                Err(stop) => stop,
                Ok(()) => DataError::InternalError(err.to_string()),
            },
            RaftError::ConfChangeInProgress
            | RaftError::Corruption(_)
            | RaftError::Snapshot(_)
            | RaftError::Wire(_)
            | RaftError::StateMachine(_) => DataError::InternalError(err.to_string()),
        }
    }
}

impl<S: StateMachine> RaftDataLog<RaftNode<S>> {
    /// Perform a Raft §3.10 planned leadership transfer to `target` (or the most caught-up voter
    /// when `None`), bounded by `timeout`.
    ///
    /// Returns `Ok(new_leader_id)` once this node observes another leader, or a mapped
    /// [`DataError`] (e.g., `NotLeader`, `Timeout`, `InvalidArgument`, or `Draining`).
    pub fn transfer_leadership(
        &self,
        target: Option<NodeId>,
        timeout: Duration,
    ) -> Result<NodeId, DataError> {
        self.log
            .transfer_leadership(target, timeout)
            .map_err(|e| self.map_raft_error(e))
    }

    /// Attempt a bounded planned leadership transfer if this replica is currently leader and
    /// `transfer_budget > Duration::ZERO`, then unconditionally stop the Raft node.
    ///
    /// Returns `Some(new_leader_id)` when leadership transferred cleanly before stopping.
    pub fn graceful_shutdown(&self, transfer_budget: Duration) -> Option<NodeId> {
        let transferred = if !transfer_budget.is_zero() && self.is_leader() {
            self.transfer_leadership(None, transfer_budget).ok()
        } else {
            None
        };
        self.shutdown();
        transferred
    }
}

impl RaftDataLog<RaftNode<DataRaftStateMachine>> {
    /// Wrap a stateful [`RaftNode<DataRaftStateMachine>`] as a snapshot-capable [`RaftDataLog`].
    ///
    /// Automatically exposes [`DataRaftStateMachine`] checkpoints through
    /// [`DataLog::state_snapshot`] so [`DataService`] recovers compacted state seamlessly across
    /// failover, restarts, and `InstallSnapshot` catch-up.
    pub fn from_node(node: Arc<RaftNode<DataRaftStateMachine>>) -> Self {
        fn query_error(err: RaftError) -> DataError {
            match err {
                RaftError::Timeout => DataError::Timeout(err.to_string()),
                RaftError::NodeStopped => DataError::Draining(err.to_string()),
                RaftError::StateMachineStopped(idx) => {
                    DataError::Draining(format!("data state machine stopped at WAL index {idx}"))
                }
                other => DataError::InternalError(other.to_string()),
            }
        }

        fn diagnose_stopped_entry(node: &RaftNode<DataRaftStateMachine>, idx: u64) -> DataError {
            if let Ok(entries) = node.replay_from(idx)
                && let Some(entry) = entries.into_iter().find(|e| e.index == idx)
            {
                let scratch = DataService::in_memory();
                if let Err(WalApplyError::Decode(err)) = scratch.apply_wal_command(
                    &entry.payload,
                    None,
                    crate::service::SessionReplayMode::Strict,
                ) {
                    return DataError::Draining(wal_decode_message(idx, &err));
                }
            }
            DataError::Draining(format!("data state machine stopped at WAL index {idx}"))
        }

        let snap_node = Arc::clone(&node);
        let provider: SnapshotProvider = Box::new(move || {
            // Capture only the O(1)-payload-clone frozen snapshot on the Raft actor thread, then
            // perform bulk serialization + CRC32C on the caller's thread so `sync_from_log()` and
            // failover takeover never stall Raft heartbeats or proposals.
            let (idx, frozen) = snap_node
                .query_state(|sm| {
                    let idx = sm.last_applied_index();
                    sm.capture_frozen_snapshot().map(|frozen| (idx, frozen))
                })
                .map_err(query_error)??;
            let bytes = frozen.encode()?;
            Ok((idx, bytes))
        });
        let (applied_bytes, initial_stopped) =
            match node.query_state(|sm| (sm.applied_bytes_counter(), Arc::clone(&sm.stopped))) {
                Ok((bytes, stopped_arc)) => (Some(bytes), Some(stopped_arc)),
                Err(RaftError::StateMachineStopped(idx)) => {
                    let lock = Arc::new(OnceLock::new());
                    let _ = lock.set(Stopped {
                        index: idx,
                        error: diagnose_stopped_entry(&node, idx),
                        transfer_term: AtomicU64::new(0),
                    });
                    (None, Some(lock))
                }
                Err(_) => (None, None),
            };
        let state_node = Arc::clone(&node);
        let stopped = OnceLock::new();
        if let Some(shared) = initial_stopped {
            let _ = stopped.set(shared);
        }
        let state_check = Box::new(move |attempt_transfer| {
            let shared = match stopped.get() {
                Some(shared) => shared,
                None => match state_node.query_state(|sm| Arc::clone(&sm.stopped)) {
                    Ok(shared) => stopped.get_or_init(|| shared),
                    Err(RaftError::StateMachineStopped(idx)) => {
                        let lock = Arc::new(OnceLock::new());
                        let _ = lock.set(Stopped {
                            index: idx,
                            error: diagnose_stopped_entry(&state_node, idx),
                            transfer_term: AtomicU64::new(0),
                        });
                        stopped.get_or_init(|| lock)
                    }
                    Err(err) => return Err(query_error(err)),
                },
            };
            if let Some(stop) = shared.get() {
                let term = state_node.leader_term().0;
                if attempt_transfer && state_node.is_leader() && stop.claim_transfer(term) {
                    let _ = state_node.transfer_leadership(None, Duration::from_secs(1));
                }
                return Err(stop.error.clone());
            }
            Ok(())
        });
        let status_node = Arc::clone(&node);
        let status_provider: CompactionStatusProvider = Box::new(move || {
            let applied_index = status_node.applied_index();
            let snapshot_index = status_node.snapshot_index();
            let bytes = applied_bytes
                .as_ref()
                .map_or(0, |c| c.load(Ordering::Relaxed));
            (applied_index, snapshot_index, bytes)
        });
        let est_node = Arc::clone(&node);
        let est_provider: EstimatedSnapshotBytesProvider = Box::new(move || {
            est_node
                .query_state(|sm| sm.service().estimated_snapshot_bytes() as u64)
                .ok()
        });
        Self {
            snapshot_provider: Some(provider),
            state_check: Some(state_check),
            compaction_status_provider: Some(status_provider),
            estimated_snapshot_bytes_provider: Some(est_provider),
            ..Self::new(node)
        }
    }
}

impl<L: ReplicatedLog + ?Sized> DataLog for RaftDataLog<L> {
    fn check_state(&self) -> Result<(), DataError> {
        self.state_check
            .as_ref()
            .map_or(Ok(()), |check| check(false))
    }

    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        let term = self.log.leader_term();
        let index = self.append_for_term(payload, term)?;
        self.check_state_and_transfer()
            .map_err(|err| DataError::Timeout(format!("proposal committed: {err}")))?;
        Ok(index)
    }

    fn refusal_generation(&self) -> u64 {
        self.log.refusal_generation()
    }

    fn append_for_term(&self, payload: &[u8], term: LeaderTerm) -> Result<u64, DataError> {
        self.check_leader()?;
        Self::check_entry_len(payload.len())?;
        let pending = self
            .log
            .submit_batch(vec![payload.to_vec()], term)
            .map_err(|err| self.map_propose_error(err))?;
        let receipts = match pending.wait_or_keep() {
            Ok(res) => res.map_err(|err| self.map_propose_error(err))?,
            Err(kept) => {
                let mut guard = self
                    .unresolved_sync_proposals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.retain(|(t, _)| *t == term);
                guard.push((term, kept));
                self.has_unresolved_sync.store(true, Ordering::Release);
                return Err(self.map_propose_error(RaftError::Timeout));
            }
        };
        receipts
            .first()
            .map(|receipt| receipt.index)
            .ok_or_else(|| DataError::Timeout("missing Raft commit receipt".into()))
    }

    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        self.append_enqueue_for_term(payload, None, None)
    }

    fn append_enqueue_for_term(
        &self,
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        let tok =
            self.submit_pending(vec![payload.to_vec()], expected_term, unless_refused_since)?;
        Ok((0, tok))
    }

    fn append_enqueue_prefixed(
        &self,
        prefix: &[u8],
        payload: &[u8],
    ) -> Result<(u64, u64), DataError> {
        self.append_enqueue_prefixed_for_term(prefix, payload, None, None)
    }

    fn append_enqueue_prefixed_for_term(
        &self,
        prefix: &[u8],
        payload: &[u8],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(u64, u64), DataError> {
        let mut combined = Vec::with_capacity(prefix.len() + payload.len());
        combined.extend_from_slice(prefix);
        combined.extend_from_slice(payload);
        let tok = self.submit_pending(vec![combined], expected_term, unless_refused_since)?;
        Ok((0, tok))
    }

    fn append_batch_enqueue(
        &self,
        payloads: &[Vec<u8>],
    ) -> Result<(Vec<u64>, u64), crate::log::BatchEnqueueError> {
        self.append_batch_enqueue_for_term(payloads, None, None)
    }

    fn append_batch_enqueue_for_term(
        &self,
        payloads: &[Vec<u8>],
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<(Vec<u64>, u64), crate::log::BatchEnqueueError> {
        if payloads.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let tok = self.submit_pending(payloads.to_vec(), expected_term, unless_refused_since)?;
        Ok((vec![0; payloads.len()], tok))
    }

    fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
        self.wait_synced_index(sync_token).map(|_| ())
    }

    fn wait_synced_index(&self, sync_token: u64) -> Result<u64, DataError> {
        if sync_token == 0 {
            return Ok(0);
        }
        let pending = self
            .pending_proposals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sync_token)
            .ok_or_else(|| {
                DataError::Timeout(format!("no receipt for Raft sync token {sync_token}"))
            })?;
        let receipts = match pending.wait_or_keep() {
            Ok(res) => res.map_err(|e| self.map_propose_error(e))?,
            Err(kept) => {
                // The actor may still append or commit this proposal. Keep the handle
                // so the caller can learn the outcome (`poll_unresolved`).
                self.pending_proposals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(sync_token, kept);
                return Err(self.map_propose_error(RaftError::Timeout));
            }
        };
        self.check_state_and_transfer()
            .map_err(|err| DataError::Timeout(format!("proposal committed: {err}")))?;
        Ok(receipts.last().map_or(0, |r| r.index))
    }

    fn is_unresolved(&self, sync_token: u64) -> bool {
        self.pending_proposals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&sync_token)
    }

    fn poll_unresolved(&self, sync_token: u64) -> UnresolvedSync {
        let mut pending = self
            .pending_proposals
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(handle) = pending.get_mut(&sync_token) else {
            return UnresolvedSync::Lost;
        };
        let Some(res) = handle.poll() else {
            return UnresolvedSync::Pending;
        };
        pending.remove(&sync_token);
        match res {
            Ok(receipts) => UnresolvedSync::Committed(receipts.last().map_or(0, |r| r.index)),
            Err(_) => UnresolvedSync::Lost,
        }
    }

    fn forget_unresolved(&self, sync_token: u64) {
        self.pending_proposals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sync_token);
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        self.check_leader()?;
        payloads
            .iter()
            .try_for_each(|p| Self::check_entry_len(p.len()))?;
        let receipts = self
            .log
            .propose_batch(payloads.to_vec())
            .map_err(|e| self.map_propose_error(e))?;
        self.check_state_and_transfer()
            .map_err(|err| DataError::Timeout(format!("batch committed: {err}")))?;
        Ok(receipts.into_iter().map(|r| r.index).collect())
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        let entries = self
            .log
            .replay_from(from_index)
            .map_err(|e| self.map_raft_error(e))?;
        self.check_state_and_transfer()?;
        Ok(entries
            .into_iter()
            .map(|e| DataLogEntry {
                index: e.index,
                term: e.term,
                payload: e.payload,
            })
            .collect())
    }

    fn leader_term(&self) -> LeaderTerm {
        self.log.leader_term()
    }

    fn advance_leader_term(&self, _term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        Ok(self.log.leader_term())
    }

    fn last_index(&self) -> u64 {
        self.log.last_index()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.log
            .compact_up_to(up_to_index)
            .map_err(|e| self.map_raft_error(e))
    }

    fn flush(&self) -> Result<(), DataError> {
        // Every Raft `propose` / `propose_batch` is already quorum-durable before returning.
        Ok(())
    }

    fn is_replicated(&self) -> bool {
        true
    }

    fn is_leader(&self) -> bool {
        self.log.is_leader()
    }

    fn check_leader(&self) -> Result<(), DataError> {
        self.check_state_and_transfer()?;
        if self.log.is_leader() {
            Ok(())
        } else {
            Err(self.not_leader_error(self.log.leader_id(), self.log.leader_term()))
        }
    }

    fn proposal_timeout(&self) -> Duration {
        self.proposal_timeout
    }

    fn actor_read_index(&self) -> Result<u64, DataError> {
        self.read_index()
    }

    fn linearize_barrier(&self) -> Result<u64, DataError> {
        #[cfg(test)]
        if let Some(hook) = AT_READ_INDEX.take() {
            hook();
            let index = self.read_index();
            self.check_state_and_transfer()?;
            return index;
        }
        let index = if self.log.has_lease() {
            Ok(self.log.last_index())
        } else {
            self.read_index()
        };
        if self.has_unresolved_sync.load(Ordering::Acquire) {
            let current_term = self.log.leader_term();
            let mut guard = self
                .unresolved_sync_proposals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(t, _)| *t == current_term);
            if guard.is_empty() {
                self.has_unresolved_sync.store(false, Ordering::Release);
            }
        }
        self.check_state_and_transfer()?;
        index
    }

    fn quorum_barrier(&self) -> Result<u64, DataError> {
        let current_term = self.log.leader_term();
        loop {
            let next = {
                let mut guard = self
                    .unresolved_sync_proposals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.retain(|(t, _)| *t == current_term);
                let item = guard.pop();
                if item.is_none() {
                    self.has_unresolved_sync.store(false, Ordering::Release);
                }
                item
            };
            let Some((term, pending)) = next else {
                break;
            };
            match pending.wait_or_keep() {
                Ok(_) => {}
                Err(kept) => {
                    let mut guard = self
                        .unresolved_sync_proposals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    guard.retain(|(t, _)| *t == current_term);
                    if term == current_term {
                        guard.push((term, kept));
                    }
                    self.has_unresolved_sync
                        .store(!guard.is_empty(), Ordering::Release);
                    return Err(self.map_propose_error(RaftError::Timeout));
                }
            }
        }
        let index = self.read_index();
        self.check_state_and_transfer()?;
        index
    }

    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        self.check_state_and_transfer()?;
        match &self.snapshot_provider {
            Some(provider) => Ok(Some(provider()?)),
            None => Ok(None),
        }
    }

    fn has_state_snapshot(&self) -> bool {
        self.snapshot_provider.is_some()
    }

    fn compaction_status(&self) -> Option<(u64, u64, u64)> {
        self.compaction_status_provider.as_ref().map(|p| p())
    }

    fn estimated_snapshot_bytes(&self) -> Option<u64> {
        self.estimated_snapshot_bytes_provider
            .as_ref()
            .and_then(|p| p())
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static AT_READ_INDEX: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}
