//! Generic multi-Raft node runtime (`RaftNode<S>`) and reusable [`ReplicatedLog`] trait.
//!
//! Connects the pure sans-I/O [`RaftCore`] with:
//! - Persistent `TCP_NODELAY` peer transport ([`TcpTransport`])
//! - Dedicated background async WAL group-commit writer ([`WalWriter`])
//! - Pluggable application [`StateMachine`]
//!
//! Shared across C1 (`ReplicatedShardLog`), C0 (`rvisor-infra-membership`),
//! and M9 (`rvisor-infra-volume`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::LeaderTerm;

use crate::raft::core::{
    CommittedEntry, DEFAULT_ELECTION_TIMEOUT_MAX_MS, DEFAULT_ELECTION_TIMEOUT_MIN_MS,
    DEFAULT_HEARTBEAT_INTERVAL_MS, PersistAck, RaftCore, RaftCoreConfig, RaftEffect, RaftError,
    RecoveredState, Role,
};
use crate::raft::transport::{PartitionControl, TcpTransport};
use crate::raft::wal::{RaftWal, WalDurability, WalWriter};
use crate::raft::wire::{ClusterConfig, ConfChange, EntryKind, NodeId, RaftRpc};

const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// Deterministic replicated state machine driven by committed Raft log entries.
pub trait StateMachine: Send + 'static {
    /// Apply one committed normal log entry at `(index, term)` and return opaque response bytes.
    fn apply(&mut self, index: u64, term: LeaderTerm, payload: &[u8]) -> Vec<u8>;

    /// Serialize the full state machine into a snapshot byte vector.
    fn encode_snapshot(&self) -> Result<Vec<u8>, String>;

    /// Replace the local state machine from snapshot bytes produced by [`Self::encode_snapshot`].
    fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), String>;
}

/// Stateless no-op [`StateMachine`] for log-only consumers (e.g. `VolumeLog` replay adapters).
#[derive(Copy, Clone, Debug, Default)]
pub struct NoopStateMachine;

impl StateMachine for NoopStateMachine {
    fn apply(&mut self, _index: u64, _term: LeaderTerm, _payload: &[u8]) -> Vec<u8> {
        Vec::new()
    }

    fn encode_snapshot(&self) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }

    fn restore_snapshot(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

/// Receipt returned once a proposed payload is quorum-committed and applied.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitReceipt {
    pub index: u64,
    pub term: LeaderTerm,
    pub response: Vec<u8>,
}

/// Generic replicated log interface shared across C1 request-log shards,
/// C0 membership, and M9 volume metadata.
pub trait ReplicatedLog: Send + Sync {
    fn propose(&self, payload: Vec<u8>) -> Result<CommitReceipt, RaftError>;
    fn propose_batch(&self, payloads: Vec<Vec<u8>>) -> Result<Vec<CommitReceipt>, RaftError>;
    fn read_index(&self) -> Result<u64, RaftError>;
    fn replay_from(&self, from_index: u64) -> Result<Vec<CommittedEntry>, RaftError>;
    fn leader_term(&self) -> LeaderTerm;
    fn last_index(&self) -> u64;
    fn compact_up_to(&self, up_to_index: u64) -> Result<(), RaftError>;
    fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, RaftError>;
    fn promote_learner(&self, node_id: NodeId) -> Result<u64, RaftError>;
    fn remove_voter(&self, node_id: NodeId) -> Result<u64, RaftError>;
    fn is_leader(&self) -> bool;
    fn leader_id(&self) -> Option<NodeId>;
    fn node_id(&self) -> NodeId;
    fn local_addr(&self) -> SocketAddr;
    fn shutdown(&self);
    fn kill(&self);
}

/// Configuration for spawning a [`RaftNode`].
#[derive(Clone, Debug)]
pub struct RaftConfig {
    pub node_id: NodeId,
    pub initial_config: ClusterConfig,
    /// State directory for `raft.wal` + `raft.snap` (`None` permitted only with `InMemory`).
    pub state_dir: Option<PathBuf>,
    pub durability: WalDurability,
    pub heartbeat_interval_ms: u64,
    pub election_timeout_min_ms: u64,
    pub election_timeout_max_ms: u64,
    pub pre_vote: bool,
    pub check_quorum: bool,
    pub check_quorum_timeout_ms: u64,
    pub default_timeout: Duration,
    pub rng_seed: Option<u64>,
}

impl RaftConfig {
    pub fn new(
        node_id: NodeId,
        initial_config: ClusterConfig,
        durability: WalDurability,
        state_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            node_id,
            initial_config,
            state_dir,
            durability,
            heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            election_timeout_min_ms: DEFAULT_ELECTION_TIMEOUT_MIN_MS,
            election_timeout_max_ms: DEFAULT_ELECTION_TIMEOUT_MAX_MS,
            pre_vote: true,
            check_quorum: true,
            check_quorum_timeout_ms: DEFAULT_ELECTION_TIMEOUT_MAX_MS * 2,
            default_timeout: DEFAULT_OP_TIMEOUT,
            rng_seed: None,
        }
    }
}

type StateQueryFn<S> = Box<dyn FnOnce(&S) + Send + 'static>;

enum ActorEvent<S: StateMachine> {
    Rpc(RaftRpc),
    WalAck(Result<PersistAck, RaftError>),
    Cmd(NodeCmd<S>),
}

enum NodeCmd<S: StateMachine> {
    ProposeBatch {
        payloads: Vec<Vec<u8>>,
        expected_term: Option<LeaderTerm>,
        reply: mpsc::SyncSender<Result<Vec<CommitReceipt>, RaftError>>,
    },
    ReadIndex {
        reply: mpsc::SyncSender<Result<u64, RaftError>>,
    },
    ReplayFrom {
        from_index: u64,
        reply: mpsc::SyncSender<Result<Vec<CommittedEntry>, RaftError>>,
    },
    CompactUpTo {
        up_to_index: u64,
        reply: mpsc::SyncSender<Result<(), RaftError>>,
    },
    ConfChange {
        change: ConfChange,
        reply: mpsc::SyncSender<Result<u64, RaftError>>,
    },
    QueryState {
        func: StateQueryFn<S>,
    },
    CheckLearnerCaughtUp {
        learner_id: NodeId,
        target_index: u64,
        reply: mpsc::SyncSender<bool>,
    },
    GetMembership {
        reply: mpsc::SyncSender<ClusterConfig>,
    },
    Shutdown,
    Kill,
}

/// Pre-bound TCP endpoint + actor inbox so multi-node clusters can discover
/// every node's ephemeral `127.0.0.1:0` address before spawning actors.
pub struct BoundRaftNode<S: StateMachine> {
    pub addr: SocketAddr,
    transport: TcpTransport,
    event_tx: mpsc::Sender<ActorEvent<S>>,
    event_rx: mpsc::Receiver<ActorEvent<S>>,
}

impl<S: StateMachine> BoundRaftNode<S> {
    /// Bind an ephemeral loopback TCP listener (`127.0.0.1:0`).
    pub fn bind_ephemeral() -> Result<Self, RaftError> {
        Self::bind("127.0.0.1:0".parse().unwrap())
    }

    /// Bind a specific socket address (passing port `0` selects an ephemeral port).
    pub fn bind(bind_addr: SocketAddr) -> Result<Self, RaftError> {
        let (event_tx, event_rx) = mpsc::channel::<ActorEvent<S>>();
        let rpc_tx = event_tx.clone();
        let transport = TcpTransport::bind(bind_addr, move |rpc| {
            rpc_tx.send(ActorEvent::Rpc(rpc)).is_ok()
        })
        .map_err(|e| RaftError::Io(e.to_string()))?;
        let addr = transport.local_addr();
        Ok(Self {
            addr,
            transport,
            event_tx,
            event_rx,
        })
    }
}

/// Thread-safe handle to a running replicated Raft node.
pub struct RaftNode<S: StateMachine> {
    node_id: NodeId,
    local_addr: SocketAddr,
    default_timeout: Duration,
    event_tx: mpsc::Sender<ActorEvent<S>>,
    partition: PartitionControl,
    role_bits: Arc<AtomicU64>,
    leader_id: Arc<AtomicU64>,
    current_term: Arc<AtomicU64>,
    commit_index: Arc<AtomicU64>,
    applied_index: Arc<AtomicU64>,
    snapshot_index: Arc<AtomicU64>,
    wal_sync_count: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl<S: StateMachine> RaftNode<S> {
    /// Spawn a Raft node with `config`, initial `state_machine`, and an optional pre-bound listener.
    pub fn spawn(
        config: RaftConfig,
        mut state_machine: S,
        bound: Option<BoundRaftNode<S>>,
    ) -> Result<Self, RaftError> {
        if config.node_id == 0 {
            return Err(RaftError::InvalidConfig("node_id must be >= 1".into()));
        }

        let BoundRaftNode {
            addr,
            mut transport,
            event_tx,
            event_rx,
        } = match bound {
            Some(b) => b,
            None => BoundRaftNode::bind_ephemeral()?,
        };

        let wal_sync_count = Arc::new(AtomicU64::new(0));
        let (recovered, wal_writer) = if config.durability == WalDurability::InMemory {
            (RecoveredState::default(), None)
        } else {
            let dir = config.state_dir.as_ref().ok_or_else(|| {
                RaftError::InvalidConfig(
                    "state_dir is required for file-backed WAL durability".into(),
                )
            })?;
            let (wal, recovered) = RaftWal::open_and_recover(dir, config.durability)?;
            if let Some(ref snap) = recovered.snapshot
                && !snap.data.is_empty()
            {
                state_machine
                    .restore_snapshot(&snap.data)
                    .map_err(RaftError::Snapshot)?;
            }
            let ack_tx = event_tx.clone();
            let writer =
                WalWriter::spawn(wal, move |ack| ack_tx.send(ActorEvent::WalAck(ack)).is_ok());
            (recovered, Some(writer))
        };

        let now_seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let rng_seed = config.rng_seed.unwrap_or_else(|| {
            let mixed = config.node_id.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                ^ now_seed.wrapping_mul(0xBF58_476D_1CE4_E5B9)
                ^ (u64::from(addr.port()).wrapping_mul(0x94D0_49BB_1331_11EB));
            if mixed == 0 { 1 } else { mixed }
        });

        let core_cfg = RaftCoreConfig {
            id: config.node_id,
            heartbeat_interval_ms: config.heartbeat_interval_ms,
            election_timeout_min_ms: config.election_timeout_min_ms,
            election_timeout_max_ms: config.election_timeout_max_ms,
            pre_vote: config.pre_vote,
            check_quorum: config.check_quorum,
            check_quorum_timeout_ms: config.check_quorum_timeout_ms,
            rng_seed,
        };

        let core = RaftCore::new(core_cfg, config.initial_config, recovered, 0);

        for &(pid, paddr) in &core.config().addrs {
            if pid != config.node_id {
                transport.register_peer(pid, paddr);
            }
        }

        let partition = transport.partition_handle();
        let role_bits = Arc::new(AtomicU64::new(role_to_u64(core.role())));
        let leader_id = Arc::new(AtomicU64::new(core.leader_id().unwrap_or(0)));
        let current_term = Arc::new(AtomicU64::new(core.current_term().0));
        let commit_index = Arc::new(AtomicU64::new(core.commit_index()));
        let applied_index = Arc::new(AtomicU64::new(core.applied_index()));
        let snapshot_index = Arc::new(AtomicU64::new(core.snapshot_index()));
        let stopped = Arc::new(AtomicBool::new(false));

        let actor = RaftActor {
            core,
            sm: state_machine,
            transport,
            wal_writer,
            event_rx,
            epoch: Instant::now(),
            next_read_req_id: 1,
            batch_waiters: HashMap::new(),
            conf_waiters: HashMap::new(),
            read_waiters: HashMap::new(),
            compact_waiters: Vec::new(),
            role_bits: Arc::clone(&role_bits),
            leader_id: Arc::clone(&leader_id),
            current_term: Arc::clone(&current_term),
            commit_index: Arc::clone(&commit_index),
            applied_index: Arc::clone(&applied_index),
            snapshot_index: Arc::clone(&snapshot_index),
            wal_sync_count: Arc::clone(&wal_sync_count),
            stopped: Arc::clone(&stopped),
        };

        let handle = thread::spawn(move || actor.run());
        Ok(Self {
            node_id: config.node_id,
            local_addr: addr,
            default_timeout: config.default_timeout,
            event_tx,
            partition,
            role_bits,
            leader_id,
            current_term,
            commit_index,
            applied_index,
            snapshot_index,
            wal_sync_count,
            stopped,
            thread: Mutex::new(Some(handle)),
        })
    }

    pub fn role(&self) -> Role {
        if self.stopped.load(Ordering::Acquire) {
            return Role::Follower;
        }
        match self.role_bits.load(Ordering::Acquire) {
            1 => Role::PreCandidate,
            2 => Role::Candidate,
            3 => Role::Leader,
            _ => Role::Follower,
        }
    }

    pub fn commit_index(&self) -> u64 {
        self.commit_index.load(Ordering::Acquire)
    }

    pub fn applied_index(&self) -> u64 {
        self.applied_index.load(Ordering::Acquire)
    }

    pub fn snapshot_index(&self) -> u64 {
        self.snapshot_index.load(Ordering::Acquire)
    }

    pub fn wal_sync_count(&self) -> u64 {
        self.wal_sync_count.load(Ordering::Acquire)
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Isolate or heal this node's TCP transport (for network partition testing).
    pub fn set_partitioned(&self, isolated: bool) {
        self.partition.set_partitioned(isolated);
    }

    pub fn is_partitioned(&self) -> bool {
        self.partition.is_partitioned()
    }

    pub fn propose_with_timeout(
        &self,
        payload: Vec<u8>,
        expected_term: Option<LeaderTerm>,
        timeout: Duration,
    ) -> Result<CommitReceipt, RaftError> {
        let mut receipts =
            self.propose_batch_with_timeout(vec![payload], expected_term, timeout)?;
        receipts.pop().ok_or(RaftError::NodeStopped)
    }

    pub fn propose_batch_with_timeout(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: Option<LeaderTerm>,
        timeout: Duration,
    ) -> Result<Vec<CommitReceipt>, RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::ProposeBatch {
                payloads,
                expected_term,
                reply: reply_tx,
            }))
            .map_err(|_| RaftError::NodeStopped)?;
        match reply_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::NodeStopped),
        }
    }

    pub fn read_index_with_timeout(&self, timeout: Duration) -> Result<u64, RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::ReadIndex { reply: reply_tx }))
            .map_err(|_| RaftError::NodeStopped)?;
        match reply_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::NodeStopped),
        }
    }

    pub fn change_membership_with_timeout(
        &self,
        change: ConfChange,
        timeout: Duration,
    ) -> Result<u64, RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::ConfChange {
                change,
                reply: reply_tx,
            }))
            .map_err(|_| RaftError::NodeStopped)?;
        match reply_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::NodeStopped),
        }
    }

    /// Execute a read-only closure directly against this node's applied [`StateMachine`].
    pub fn query_state<R, F>(&self, f: F) -> Result<R, RaftError>
    where
        F: FnOnce(&S) -> R + Send + 'static,
        R: Send + 'static,
    {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let func: StateQueryFn<S> = Box::new(move |sm: &S| {
            let _ = tx.send(f(sm));
        });
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::QueryState { func }))
            .map_err(|_| RaftError::NodeStopped)?;
        match rx.recv_timeout(self.default_timeout) {
            Ok(val) => Ok(val),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::NodeStopped),
        }
    }

    /// Perform a linearizable read: confirm leadership via `ReadIndex` (waiting until
    /// `applied_index >= read_index`), then execute `f(&state_machine)`.
    pub fn linearizable_query<R, F>(&self, f: F) -> Result<R, RaftError>
    where
        F: FnOnce(&S) -> R + Send + 'static,
        R: Send + 'static,
    {
        let _idx = self.read_index()?;
        self.query_state(f)
    }

    pub fn is_learner_caught_up(&self, learner_id: NodeId, target_index: u64) -> bool {
        if self.stopped.load(Ordering::Acquire) {
            return false;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .event_tx
            .send(ActorEvent::Cmd(NodeCmd::CheckLearnerCaughtUp {
                learner_id,
                target_index,
                reply: reply_tx,
            }))
            .is_err()
        {
            return false;
        }
        reply_rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or(false)
    }

    pub fn wait_learner_caught_up(
        &self,
        learner_id: NodeId,
        target_index: u64,
        timeout: Duration,
    ) -> Result<(), RaftError> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.stopped.load(Ordering::Acquire) {
                return Err(RaftError::NodeStopped);
            }
            if self.is_learner_caught_up(learner_id, target_index) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(2));
        }
        Err(RaftError::Timeout)
    }

    pub fn membership(&self) -> Result<ClusterConfig, RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::GetMembership { reply: reply_tx }))
            .map_err(|_| RaftError::NodeStopped)?;
        match reply_rx.recv_timeout(self.default_timeout) {
            Ok(cfg) => Ok(cfg),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::NodeStopped),
        }
    }
}

impl<S: StateMachine> ReplicatedLog for RaftNode<S> {
    fn propose(&self, payload: Vec<u8>) -> Result<CommitReceipt, RaftError> {
        self.propose_with_timeout(payload, None, self.default_timeout)
    }

    fn propose_batch(&self, payloads: Vec<Vec<u8>>) -> Result<Vec<CommitReceipt>, RaftError> {
        self.propose_batch_with_timeout(payloads, None, self.default_timeout)
    }

    fn read_index(&self) -> Result<u64, RaftError> {
        self.read_index_with_timeout(self.default_timeout)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<CommittedEntry>, RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::ReplayFrom {
                from_index,
                reply: reply_tx,
            }))
            .map_err(|_| RaftError::NodeStopped)?;
        match reply_rx.recv_timeout(self.default_timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::NodeStopped),
        }
    }

    fn leader_term(&self) -> LeaderTerm {
        LeaderTerm(self.current_term.load(Ordering::Acquire))
    }

    fn last_index(&self) -> u64 {
        self.commit_index.load(Ordering::Acquire)
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::CompactUpTo {
                up_to_index,
                reply: reply_tx,
            }))
            .map_err(|_| RaftError::NodeStopped)?;
        match reply_rx.recv_timeout(self.default_timeout) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::NodeStopped),
        }
    }

    fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, RaftError> {
        self.change_membership_with_timeout(
            ConfChange::AddLearner { node_id, addr },
            self.default_timeout,
        )
    }

    fn promote_learner(&self, node_id: NodeId) -> Result<u64, RaftError> {
        self.change_membership_with_timeout(
            ConfChange::PromoteLearner { node_id },
            self.default_timeout,
        )
    }

    fn remove_voter(&self, node_id: NodeId) -> Result<u64, RaftError> {
        self.change_membership_with_timeout(
            ConfChange::RemoveVoter { node_id },
            self.default_timeout,
        )
    }

    fn is_leader(&self) -> bool {
        !self.stopped.load(Ordering::Acquire) && self.role_bits.load(Ordering::Acquire) == 3
    }

    fn leader_id(&self) -> Option<NodeId> {
        let v = self.leader_id.load(Ordering::Acquire);
        if v == 0 { None } else { Some(v) }
    }

    fn node_id(&self) -> NodeId {
        self.node_id
    }

    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.role_bits.store(0, Ordering::Release);
        let _ = self.event_tx.send(ActorEvent::Cmd(NodeCmd::Shutdown));
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }

    fn kill(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.role_bits.store(0, Ordering::Release);
        // Immediately cut sockets so peers observe instant teardown before thread join.
        self.partition.set_partitioned(true);
        let _ = self.event_tx.send(ActorEvent::Cmd(NodeCmd::Kill));
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl<S: StateMachine> Drop for RaftNode<S> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// --- Internal actor implementation ---

type BatchReplyTx = mpsc::SyncSender<Result<Vec<CommitReceipt>, RaftError>>;

struct BatchWaiterShared {
    term: LeaderTerm,
    remaining: usize,
    receipts: Vec<Option<CommitReceipt>>,
    reply: Option<BatchReplyTx>,
}

struct BatchWaiterSlot {
    shared: Arc<Mutex<BatchWaiterShared>>,
    slot: usize,
}

struct ConfWaiter {
    term: LeaderTerm,
    reply: mpsc::SyncSender<Result<u64, RaftError>>,
}

struct CompactWaiter {
    persist_id: u64,
    reply: mpsc::SyncSender<Result<(), RaftError>>,
}

struct QueuedPropose {
    payloads: Vec<Vec<u8>>,
    expected_term: Option<LeaderTerm>,
    reply: mpsc::SyncSender<Result<Vec<CommitReceipt>, RaftError>>,
}

struct RaftActor<S: StateMachine> {
    core: RaftCore,
    sm: S,
    transport: TcpTransport,
    wal_writer: Option<WalWriter>,
    event_rx: mpsc::Receiver<ActorEvent<S>>,
    epoch: Instant,

    next_read_req_id: u64,
    batch_waiters: HashMap<u64, BatchWaiterSlot>,
    conf_waiters: HashMap<u64, ConfWaiter>,
    read_waiters: HashMap<u64, mpsc::SyncSender<Result<u64, RaftError>>>,
    compact_waiters: Vec<CompactWaiter>,

    role_bits: Arc<AtomicU64>,
    leader_id: Arc<AtomicU64>,
    current_term: Arc<AtomicU64>,
    commit_index: Arc<AtomicU64>,
    applied_index: Arc<AtomicU64>,
    snapshot_index: Arc<AtomicU64>,
    wal_sync_count: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
}

impl<S: StateMachine> RaftActor<S> {
    #[inline]
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn publish_status(&self) {
        self.role_bits
            .store(role_to_u64(self.core.role()), Ordering::Release);
        self.leader_id
            .store(self.core.leader_id().unwrap_or(0), Ordering::Release);
        self.current_term
            .store(self.core.current_term().0, Ordering::Release);
        self.commit_index
            .store(self.core.commit_index(), Ordering::Release);
        self.applied_index
            .store(self.core.applied_index(), Ordering::Release);
        self.snapshot_index
            .store(self.core.snapshot_index(), Ordering::Release);
        if let Some(w) = &self.wal_writer {
            self.wal_sync_count.store(w.sync_count(), Ordering::Relaxed);
        }
    }

    fn run(mut self) {
        let mut effects = Vec::with_capacity(64);
        let mut drained = Vec::with_capacity(64);
        let mut pending_acks = Vec::with_capacity(16);
        let mut pending_rpcs = Vec::with_capacity(64);
        let mut queued_proposes = Vec::with_capacity(32);
        let mut other_cmds = Vec::with_capacity(16);

        let mut shutdown = false;
        let mut hard_kill = false;

        while !shutdown && !hard_kill {
            let now = self.now_ms();
            let deadline = self.core.next_deadline_ms();
            let wait = Duration::from_millis(deadline.saturating_sub(now));

            let first = match self.event_rx.recv_timeout(wait) {
                Ok(ev) => Some(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };

            drained.clear();
            if let Some(ev) = first {
                drained.push(ev);
            }
            while let Ok(ev) = self.event_rx.try_recv() {
                drained.push(ev);
            }

            pending_acks.clear();
            pending_rpcs.clear();
            queued_proposes.clear();
            other_cmds.clear();

            for ev in drained.drain(..) {
                match ev {
                    ActorEvent::WalAck(ack) => pending_acks.push(ack),
                    ActorEvent::Rpc(rpc) => pending_rpcs.push(rpc),
                    ActorEvent::Cmd(cmd) => match cmd {
                        NodeCmd::Shutdown => shutdown = true,
                        NodeCmd::Kill => {
                            hard_kill = true;
                            break;
                        }
                        NodeCmd::ProposeBatch {
                            payloads,
                            expected_term,
                            reply,
                        } => queued_proposes.push(QueuedPropose {
                            payloads,
                            expected_term,
                            reply,
                        }),
                        other => other_cmds.push(other),
                    },
                }
            }

            if hard_kill {
                break;
            }

            let now = self.now_ms();

            // 1. Process WAL durability acknowledgments first so commits & deferred RPCs release promptly.
            for ack_res in pending_acks.drain(..) {
                match ack_res {
                    Ok(ack) => {
                        self.core.on_persisted(ack, now, &mut effects);
                        self.resolve_compact_waiters(ack.persist_id, Ok(()));
                    }
                    Err(err) => {
                        self.fail_all_compact_waiters(err);
                    }
                }
            }

            // 2. Process inbound Raft RPCs.
            for rpc in pending_rpcs.drain(..) {
                self.core.handle_rpc(rpc, now, &mut effects);
            }
            self.drain_effects(now, &mut effects);

            // 3. Coalesce all pending client proposals into ONE RaftCore batch & ONE WAL group-commit!
            if !queued_proposes.is_empty() {
                let batch = std::mem::take(&mut queued_proposes);
                self.handle_coalesced_proposals(batch, now, &mut effects);
                self.drain_effects(now, &mut effects);
            }

            // 4. Process other commands (ReadIndex, ConfChange, Compact, Replay, Queries).
            for cmd in other_cmds.drain(..) {
                self.handle_other_cmd(cmd, now, &mut effects);
                self.drain_effects(now, &mut effects);
            }

            // 5. Advance timers.
            let now_tick = self.now_ms();
            self.core.tick(now_tick, &mut effects);
            self.drain_effects(now_tick, &mut effects);
            self.publish_status();
        }

        // Teardown.
        self.fail_all_waiters(RaftError::NodeStopped);
        if hard_kill {
            if let Some(mut w) = self.wal_writer.take() {
                w.abort_immediate();
            }
        } else if let Some(mut w) = self.wal_writer.take() {
            w.shutdown_graceful();
        }
        self.transport.shutdown();
        self.stopped.store(true, Ordering::Release);
        self.publish_status();
    }

    fn handle_coalesced_proposals(
        &mut self,
        proposals: Vec<QueuedPropose>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if !self.core.is_leader() {
            let err = RaftError::NotLeader {
                leader_hint: self.core.leader_id(),
                current_term: self.core.current_term(),
            };
            for p in proposals {
                let _ = p.reply.send(Err(err.clone()));
            }
            return;
        }

        let cur_term = self.core.current_term();
        let mut flat_payloads = Vec::new();
        let mut accepted: Vec<(usize, BatchReplyTx)> = Vec::with_capacity(proposals.len());

        for p in proposals {
            if let Some(exp) = p.expected_term
                && exp != cur_term
            {
                let _ = p.reply.send(Err(RaftError::StaleLeaderTerm {
                    expected: exp,
                    actual: cur_term,
                }));
                continue;
            }
            let count = p.payloads.len();
            if count == 0 {
                let _ = p.reply.send(Ok(Vec::new()));
                continue;
            }
            flat_payloads.extend(p.payloads);
            accepted.push((count, p.reply));
        }

        if flat_payloads.is_empty() {
            return;
        }

        match self
            .core
            .propose_batch(flat_payloads, Some(cur_term), now_ms, effects)
        {
            Ok(assigned) => {
                let mut cursor = 0usize;
                for (count, reply) in accepted {
                    let shared = Arc::new(Mutex::new(BatchWaiterShared {
                        term: cur_term,
                        remaining: count,
                        receipts: vec![None; count],
                        reply: Some(reply),
                    }));
                    for slot in 0..count {
                        let (idx, _term) = assigned[cursor];
                        cursor += 1;
                        self.batch_waiters.insert(
                            idx,
                            BatchWaiterSlot {
                                shared: Arc::clone(&shared),
                                slot,
                            },
                        );
                    }
                }
            }
            Err(err) => {
                for (_, reply) in accepted {
                    let _ = reply.send(Err(err.clone()));
                }
            }
        }
    }

    fn handle_other_cmd(&mut self, cmd: NodeCmd<S>, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        match cmd {
            NodeCmd::ReadIndex { reply } => {
                let req_id = self.next_read_req_id;
                self.next_read_req_id += 1;
                self.read_waiters.insert(req_id, reply);
                self.core.read_index(req_id, now_ms, effects);
            }
            NodeCmd::ReplayFrom { from_index, reply } => {
                let entries = self.core.replay_committed_from(from_index);
                let _ = reply.send(Ok(entries));
            }
            NodeCmd::CompactUpTo { up_to_index, reply } => {
                let applied = self.core.applied_index();
                let persisted = self.core.persisted_index();
                let max_safe = applied.min(persisted);
                if up_to_index <= self.core.snapshot_index()
                    || max_safe <= self.core.snapshot_index()
                {
                    let _ = reply.send(Ok(()));
                    return;
                }
                let snap_bytes = match self.sm.encode_snapshot() {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = reply.send(Err(RaftError::Snapshot(e)));
                        return;
                    }
                };
                // For stateful state machines (`!snap_bytes.is_empty()`), the encoded snapshot
                // represents the state machine at exact `applied`, so compact up to `applied`
                // (never mislabeling a snapshot at `applied` with an earlier index).
                let target = if snap_bytes.is_empty() {
                    up_to_index.min(max_safe)
                } else {
                    if applied > persisted {
                        let _ = reply.send(Err(RaftError::Snapshot(
                            "cannot compact before applied entries are durable on WAL".into(),
                        )));
                        return;
                    }
                    applied
                };

                let prev_effects_len = effects.len();
                match self.core.compact(target, snap_bytes, effects) {
                    Ok(false) => {
                        let _ = reply.send(Ok(()));
                    }
                    Ok(true) => {
                        // Find the emitted snapshot `persist_id` so we reply only once durable!
                        let snap_persist_id =
                            effects[prev_effects_len..]
                                .iter()
                                .rev()
                                .find_map(|eff| match eff {
                                    RaftEffect::Persist(req) if req.snapshot.is_some() => {
                                        Some(req.persist_id)
                                    }
                                    _ => None,
                                });
                        if let Some(pid) = snap_persist_id {
                            self.compact_waiters.push(CompactWaiter {
                                persist_id: pid,
                                reply,
                            });
                        } else {
                            let _ = reply.send(Ok(()));
                        }
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            NodeCmd::ConfChange { change, reply } => {
                match self.core.propose_conf_change(change, now_ms, effects) {
                    Ok((idx, term)) => {
                        self.conf_waiters.insert(idx, ConfWaiter { term, reply });
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            NodeCmd::QueryState { func } => {
                func(&self.sm);
            }
            NodeCmd::CheckLearnerCaughtUp {
                learner_id,
                target_index,
                reply,
            } => {
                let ok = self.core.is_learner_caught_up(learner_id, target_index);
                let _ = reply.send(ok);
            }
            NodeCmd::GetMembership { reply } => {
                let _ = reply.send(self.core.config().clone());
            }
            NodeCmd::ProposeBatch { .. } | NodeCmd::Shutdown | NodeCmd::Kill => {}
        }
    }

    fn drain_effects(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        let mut next_round = Vec::new();
        while !effects.is_empty() {
            let current = std::mem::take(effects);
            for eff in current {
                match eff {
                    RaftEffect::SendRpc { to, rpc } => {
                        if let Ok(frame) = rpc.encode_frame() {
                            self.transport.send_frame(to, frame);
                        }
                    }
                    RaftEffect::BroadcastRpc { targets, rpc } => {
                        if let Ok(frame) = rpc.encode_frame() {
                            let shared = Arc::new(frame);
                            for pid in targets {
                                self.transport.send_shared_frame(pid, Arc::clone(&shared));
                            }
                        }
                    }
                    RaftEffect::Persist(req) => {
                        let pid = req.persist_id;
                        if let Some(writer) = &self.wal_writer {
                            if let Err(err) = writer.enqueue(req) {
                                self.fail_all_compact_waiters(err);
                            }
                        } else {
                            // InMemory durability: acknowledge immediately and flush any
                            // released outbound RPCs before running local `ApplyCommitted`.
                            let mut immediate = Vec::new();
                            self.core.on_persisted(
                                PersistAck { persist_id: pid },
                                now_ms,
                                &mut immediate,
                            );
                            self.resolve_compact_waiters(pid, Ok(()));
                            for imm in immediate {
                                match imm {
                                    RaftEffect::SendRpc { to, rpc } => {
                                        if let Ok(frame) = rpc.encode_frame() {
                                            self.transport.send_frame(to, frame);
                                        }
                                    }
                                    RaftEffect::BroadcastRpc { targets, rpc } => {
                                        if let Ok(frame) = rpc.encode_frame() {
                                            let shared = Arc::new(frame);
                                            for peer in targets {
                                                self.transport
                                                    .send_shared_frame(peer, Arc::clone(&shared));
                                            }
                                        }
                                    }
                                    other => next_round.push(other),
                                }
                            }
                        }
                    }
                    RaftEffect::InstallLocalSnapshot(snap) => {
                        if !snap.data.is_empty() {
                            let _ = self.sm.restore_snapshot(&snap.data);
                        }
                        self.fail_waiters_up_to(snap.last_included_index);
                    }
                    RaftEffect::ApplyCommitted {
                        up_to_index,
                        entries,
                    } => {
                        for entry in entries {
                            match entry.kind {
                                EntryKind::Normal => {
                                    let response =
                                        self.sm.apply(entry.index, entry.term, &entry.payload);
                                    if let Some(waiter) = self.batch_waiters.remove(&entry.index) {
                                        let mut guard =
                                            waiter.shared.lock().unwrap_or_else(|e| e.into_inner());
                                        if guard.term == entry.term {
                                            guard.receipts[waiter.slot] = Some(CommitReceipt {
                                                index: entry.index,
                                                term: entry.term,
                                                response,
                                            });
                                            guard.remaining = guard.remaining.saturating_sub(1);
                                            if guard.remaining == 0
                                                && let Some(tx) = guard.reply.take()
                                            {
                                                let out: Vec<CommitReceipt> = guard
                                                    .receipts
                                                    .iter_mut()
                                                    .filter_map(Option::take)
                                                    .collect();
                                                let _ = tx.send(Ok(out));
                                            }
                                        } else if let Some(tx) = guard.reply.take() {
                                            let _ = tx.send(Err(RaftError::NotLeader {
                                                leader_hint: self.core.leader_id(),
                                                current_term: self.core.current_term(),
                                            }));
                                        }
                                    }
                                }
                                EntryKind::Noop => {}
                                EntryKind::ConfChange => {
                                    if let Some(w) = self.conf_waiters.remove(&entry.index) {
                                        if w.term == entry.term {
                                            let _ = w.reply.send(Ok(entry.index));
                                        } else {
                                            let _ = w.reply.send(Err(RaftError::NotLeader {
                                                leader_hint: self.core.leader_id(),
                                                current_term: self.core.current_term(),
                                            }));
                                        }
                                    }
                                }
                            }
                        }
                        self.core.on_applied(up_to_index, &mut next_round);
                    }
                    RaftEffect::CompleteReadIndex { req_id, result } => {
                        if let Some(tx) = self.read_waiters.remove(&req_id) {
                            let _ = tx.send(result);
                        }
                    }
                    RaftEffect::ConfigChanged(cfg) => {
                        let my_id = self.core.id();
                        for &(pid, addr) in &cfg.addrs {
                            if pid != my_id {
                                self.transport.register_peer(pid, addr);
                            }
                        }
                    }
                    RaftEffect::LeadershipLost {
                        leader_hint,
                        current_term,
                    } => {
                        let err = RaftError::NotLeader {
                            leader_hint,
                            current_term,
                        };
                        self.fail_proposal_waiters(err);
                    }
                }
            }
            std::mem::swap(effects, &mut next_round);
        }
    }

    fn resolve_compact_waiters(&mut self, persist_id: u64, res: Result<(), RaftError>) {
        let mut remaining = Vec::new();
        for w in self.compact_waiters.drain(..) {
            if w.persist_id <= persist_id {
                let _ = w.reply.send(res.clone());
            } else {
                remaining.push(w);
            }
        }
        self.compact_waiters = remaining;
    }

    fn fail_all_compact_waiters(&mut self, err: RaftError) {
        for w in self.compact_waiters.drain(..) {
            let _ = w.reply.send(Err(err.clone()));
        }
    }

    fn fail_waiters_up_to(&mut self, max_index: u64) {
        let err = RaftError::NotLeader {
            leader_hint: self.core.leader_id(),
            current_term: self.core.current_term(),
        };
        let keys: Vec<u64> = self
            .batch_waiters
            .keys()
            .copied()
            .filter(|&idx| idx <= max_index)
            .collect();
        for k in keys {
            if let Some(slot) = self.batch_waiters.remove(&k) {
                let mut guard = slot.shared.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(tx) = guard.reply.take() {
                    let _ = tx.send(Err(err.clone()));
                }
            }
        }
        let ckeys: Vec<u64> = self
            .conf_waiters
            .keys()
            .copied()
            .filter(|&idx| idx <= max_index)
            .collect();
        for k in ckeys {
            if let Some(w) = self.conf_waiters.remove(&k) {
                let _ = w.reply.send(Err(err.clone()));
            }
        }
    }

    fn fail_proposal_waiters(&mut self, err: RaftError) {
        for (_, slot) in self.batch_waiters.drain() {
            let mut guard = slot.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tx) = guard.reply.take() {
                let _ = tx.send(Err(err.clone()));
            }
        }
        for (_, w) in self.conf_waiters.drain() {
            let _ = w.reply.send(Err(err.clone()));
        }
    }

    fn fail_all_waiters(&mut self, err: RaftError) {
        self.fail_proposal_waiters(err.clone());
        for (_, tx) in self.read_waiters.drain() {
            let _ = tx.send(Err(err.clone()));
        }
        self.fail_all_compact_waiters(err);
    }
}

fn role_to_u64(role: Role) -> u64 {
    match role {
        Role::Follower => 0,
        Role::PreCandidate => 1,
        Role::Candidate => 2,
        Role::Leader => 3,
    }
}
