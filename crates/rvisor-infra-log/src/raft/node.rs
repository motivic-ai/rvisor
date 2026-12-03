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
    DEFAULT_HEARTBEAT_INTERVAL_MS, DEFAULT_LEASE_MARGIN_MS, HardState, MIN_LEASE_MARGIN_MS,
    PersistAck, RaftCore, RaftCoreConfig, RaftEffect, RaftError, RecoveredState, Role, Snapshot,
};
use crate::raft::transport::{PartitionControl, RaftPeerMtlsConfig, TcpTransport};
use crate::raft::wal::{
    RaftWal, TempSnapshotFile, WalDurability, WalWriter, async_snapshot_tmp_path,
    write_snapshot_streaming_to_path,
};
use crate::raft::wire::{
    ClusterConfig, ConfChange, DEFAULT_SNAPSHOT_CHUNK_BYTES, EntryKind, MAX_APPEND_ENTRIES_BYTES,
    MAX_PROPOSAL_BYTES, MAX_TOTAL_SNAPSHOT_BYTES, NodeId, RaftRpc,
};

const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// Deterministic replicated state machine driven by committed Raft log entries.
/// A stopped member still stores and acknowledges entries and counts toward the commit quorum.
pub trait StateMachine: Send + 'static {
    /// Apply one committed normal log entry at `(index, term)` and return opaque response bytes.
    fn apply(&mut self, index: u64, term: LeaderTerm, payload: &[u8]) -> Vec<u8>;

    /// The first entry this machine could not apply. It applies nothing from that index
    /// onward until a covering snapshot restores a usable state. The index must be nonzero.
    /// A stop begins only in `apply`: the first `Some(n)` must follow the `apply` of entry `n`.
    fn stopped_at(&self) -> Option<u64> {
        None
    }

    /// Invoked when a newly elected leader's commit barrier (`EntryKind::Noop`) commits in `term`.
    ///
    /// Default is a no-op; stateful machines that track monotonic leader terms or
    /// abort stale in-flight intents on leader takeover (such as `ShardStateMachine`)
    /// override this hook.
    fn on_leader_noop(&mut self, _term: LeaderTerm) {}

    /// Serialize the full state machine into a snapshot byte vector.
    fn encode_snapshot(&self) -> Result<Vec<u8>, String>;

    /// Optional copy-on-write / cheap-handle capture called on the Raft loop thread.
    ///
    /// If `Some(encode_fn)` is returned, `RaftNode` runs `encode_fn` on a dedicated background
    /// thread so large state-machine serialization + CRC32C + `raft.snap` write/fsync never stall
    /// Raft heartbeats or WAL appends. Returning `None` falls back to synchronous `encode_snapshot()`.
    fn begin_async_snapshot(&self) -> Option<Box<dyn FnOnce() -> Vec<u8> + Send + 'static>> {
        None
    }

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

/// Handle for a proposal batch already queued onto a [`RaftNode`] actor.
///
/// Waiting on it yields the same result as [`RaftNode::propose_batch_with_timeout`].
pub struct PendingProposal {
    inner: PendingProposalInner,
}

enum PendingProposalInner {
    Queued {
        reply_rx: mpsc::Receiver<Result<Vec<CommitReceipt>, RaftError>>,
        current_term: Arc<AtomicU64>,
        default_timeout: Duration,
    },
    Ready(Result<Vec<CommitReceipt>, RaftError>),
}

impl PendingProposal {
    /// Wrap an already-resolved batch outcome.
    pub fn ready(result: Result<Vec<CommitReceipt>, RaftError>) -> Self {
        Self {
            inner: PendingProposalInner::Ready(result),
        }
    }

    /// Wait up to the node's configured `default_timeout` for the batch to commit. The time is
    /// counted from this call, not from the submission.
    pub fn wait(self) -> Result<Vec<CommitReceipt>, RaftError> {
        match self.inner {
            PendingProposalInner::Queued {
                default_timeout, ..
            } => self.wait_timeout(default_timeout),
            PendingProposalInner::Ready(res) => res,
        }
    }

    /// Like [`Self::wait`], but when the time runs out the handle comes back instead of
    /// [`RaftError::Timeout`]. The proposal is still with the node, and [`Self::poll`] on the
    /// returned handle says later what became of it.
    pub fn wait_or_keep(self) -> Result<Result<Vec<CommitReceipt>, RaftError>, Self> {
        match self.inner {
            PendingProposalInner::Ready(res) => Ok(res),
            PendingProposalInner::Queued {
                reply_rx,
                current_term,
                default_timeout,
            } => match reply_rx.recv_timeout(default_timeout) {
                Ok(res) => Ok(res),
                Err(mpsc::RecvTimeoutError::Timeout) => Err(Self {
                    inner: PendingProposalInner::Queued {
                        reply_rx,
                        current_term,
                        default_timeout,
                    },
                }),
                Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Err(RaftError::OutcomeUnknown {
                    leader_hint: None,
                    current_term: LeaderTerm(current_term.load(Ordering::Acquire)),
                })),
            },
        }
    }

    /// The outcome if the node has reported one, without waiting. It is handed out once: after
    /// `Some`, the handle is spent, and polled again it answers `Some(Err(NodeStopped))`.
    pub fn poll(&mut self) -> Option<Result<Vec<CommitReceipt>, RaftError>> {
        let res = match &self.inner {
            PendingProposalInner::Ready(_) => None,
            PendingProposalInner::Queued {
                reply_rx,
                current_term,
                ..
            } => match reply_rx.try_recv() {
                Ok(res) => Some(res),
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(RaftError::OutcomeUnknown {
                    leader_hint: None,
                    current_term: LeaderTerm(current_term.load(Ordering::Acquire)),
                })),
            },
        };
        let spent = PendingProposalInner::Ready(Err(RaftError::NodeStopped));
        match std::mem::replace(&mut self.inner, spent) {
            PendingProposalInner::Ready(ready) => Some(ready),
            PendingProposalInner::Queued { .. } => res,
        }
    }

    /// Wait up to `timeout` for the batch to commit.
    pub fn wait_timeout(self, timeout: Duration) -> Result<Vec<CommitReceipt>, RaftError> {
        match self.inner {
            PendingProposalInner::Ready(res) => res,
            PendingProposalInner::Queued {
                reply_rx,
                current_term,
                ..
            } => match reply_rx.recv_timeout(timeout) {
                Ok(res) => res,
                Err(mpsc::RecvTimeoutError::Timeout) => Err(RaftError::Timeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(RaftError::OutcomeUnknown {
                    leader_hint: None,
                    current_term: LeaderTerm(current_term.load(Ordering::Acquire)),
                }),
            },
        }
    }
}

/// Generic replicated log interface shared across C1 request-log shards,
/// C0 membership, and M9 volume metadata.
///
/// A failed `propose` is either a clean rejection or an unknown outcome; [`RaftError`] says
/// which, and only the first is safe to resend blindly.
pub trait ReplicatedLog: Send + Sync {
    fn propose(&self, payload: Vec<u8>) -> Result<CommitReceipt, RaftError>;
    fn propose_batch(&self, payloads: Vec<Vec<u8>>) -> Result<Vec<CommitReceipt>, RaftError>;
    /// Queue a batch without waiting for its commit. Two calls made one after the other are
    /// appended in that order when both are accepted. `expected_term` is the term the caller
    /// read when it started its sequence of submissions. A submission refused for its term
    /// (`StaleLeaderTerm`) means every later submission pinned to that term is refused as well.
    /// A submission refused as `NotLeader` while a leadership transfer is in progress, or for
    /// its size (`Wire`), says nothing about later ones: when the transfer is abandoned the node
    /// leads on in the same term and accepts them. A caller whose writes build on one another
    /// can declare that dependency with [`Self::submit_batch_unless_refused_since`].
    ///
    /// The default is for a log with no queue of its own: it compares the term, then proposes
    /// and waits, and nothing fences between the two. It is not a way to wrap a real node.
    fn submit_batch(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: LeaderTerm,
    ) -> Result<PendingProposal, RaftError> {
        let actual = self.leader_term();
        if actual != expected_term {
            return Ok(PendingProposal::ready(Err(RaftError::StaleLeaderTerm {
                expected: expected_term,
                actual,
            })));
        }
        Ok(PendingProposal::ready(self.propose_batch(payloads)))
    }
    /// Number of proposals this actor has refused before append for a cause of their own.
    /// One refused only for its dependency is not counted.
    fn refusal_generation(&self) -> u64 {
        0
    }
    /// Queue a term-pinned batch whose preparation may depend on earlier proposals.
    /// The Raft actor checks the generation in FIFO order before assigning indices.
    /// The caller reads [`Self::refusal_generation`] once, before it submits the first proposal
    /// of a chain, and passes that value with every later one: read again mid-chain, it can
    /// follow a refusal the caller has not heard of, and the dependent batch is accepted.
    fn submit_batch_unless_refused_since(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: LeaderTerm,
        unless_refused_since: Option<u64>,
    ) -> Result<PendingProposal, RaftError> {
        if unless_refused_since.is_some_and(|g| g != self.refusal_generation()) {
            return Ok(PendingProposal::ready(Err(RaftError::NotLeader {
                leader_hint: self.leader_id(),
                current_term: self.leader_term(),
            })));
        }
        self.submit_batch(payloads, expected_term)
    }
    fn read_index(&self) -> Result<u64, RaftError>;
    fn replay_from(&self, from_index: u64) -> Result<Vec<CommittedEntry>, RaftError>;
    fn leader_term(&self) -> LeaderTerm;
    fn last_index(&self) -> u64;
    /// Compact the local Raft log into a durable snapshot covering at least `up_to_index`.
    ///
    /// For stateful [`StateMachine`] implementations (where `encode_snapshot()` returns
    /// non-empty bytes), the snapshot reflects the state machine at the node's exact
    /// `applied_index`, so compaction compacts through `applied_index` (which may advance
    /// beyond `up_to_index`) rather than mislabeling a snapshot with an earlier index.
    /// Stateless state machines (returning empty snapshot bytes, such as
    /// [`NoopStateMachine`]) compact up to `min(up_to_index, applied_index, persisted_index)`.
    fn compact_up_to(&self, up_to_index: u64) -> Result<(), RaftError>;
    fn add_learner(&self, node_id: NodeId, addr: SocketAddr) -> Result<u64, RaftError>;
    fn promote_learner(&self, node_id: NodeId) -> Result<u64, RaftError>;
    fn remove_voter(&self, node_id: NodeId) -> Result<u64, RaftError>;
    fn is_leader(&self) -> bool;
    /// `true` while a read of this leader's applied state is linearizable without a ReadIndex
    /// round. Read right after asking; `false` means use [`ReplicatedLog::read_index`].
    /// Always `false` unless [`RaftConfig::lease_reads`] is on; see
    /// [`RaftCore::lease_until_ms`] for when that is safe.
    fn has_lease(&self) -> bool {
        false
    }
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
    /// Off by default. See [`RaftCoreConfig::lease_reads`] and [`RaftCore::lease_until_ms`]:
    /// only once every voter runs a build with the start-up vote refusal and the same timeouts.
    pub lease_reads: bool,
    /// See [`RaftCoreConfig::lease_margin_ms`]; must be the same on every voter and at least
    /// [`MIN_LEASE_MARGIN_MS`] when `lease_reads` is on.
    pub lease_margin_ms: u64,
    pub default_timeout: Duration,
    pub rng_seed: Option<u64>,
    /// Maximum payload bytes per `InstallSnapshot` RPC chunk (default: 4 MiB).
    pub snapshot_chunk_bytes: usize,
    /// Optional peer mTLS 1.3 configuration for Raft inter-node transport.
    ///
    /// When `None`, the node uses plaintext TCP peer transport.
    pub peer_mtls: Option<RaftPeerMtlsConfig>,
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
            lease_reads: false,
            lease_margin_ms: DEFAULT_LEASE_MARGIN_MS,
            default_timeout: DEFAULT_OP_TIMEOUT,
            rng_seed: None,
            snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
            peer_mtls: None,
        }
    }

    /// Configure peer mTLS 1.3 transport for this Raft node.
    pub fn with_peer_mtls(mut self, mtls: RaftPeerMtlsConfig) -> Self {
        self.peer_mtls = Some(mtls);
        self
    }
}

type StateQueryFn<S> = Box<dyn FnOnce(Result<&S, RaftError>) + Send + 'static>;

struct PrewrittenSnapshot {
    tmp_file: TempSnapshotFile,
    bytes_written: u64,
}

struct AsyncCompactPayload {
    data: Arc<[u8]>,
    prewritten: Option<PrewrittenSnapshot>,
}

struct AsyncCompactDone {
    snap_index: u64,
    result: Result<AsyncCompactPayload, RaftError>,
}

enum ActorEvent<S: StateMachine> {
    Rpc(RaftRpc),
    WalAck(Result<PersistAck, RaftError>),
    AsyncCompactDone(AsyncCompactDone),
    Cmd(NodeCmd<S>),
}

enum NodeCmd<S: StateMachine> {
    ProposeBatch {
        payloads: Vec<Vec<u8>>,
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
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
    TransferLeadership {
        target: Option<NodeId>,
        deadline: Instant,
        reply: mpsc::SyncSender<Result<NodeId, RaftError>>,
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

    /// Bind an ephemeral loopback TCP listener (`127.0.0.1:0`) with peer mTLS 1.3 enabled.
    pub fn bind_ephemeral_with_mtls(mtls: RaftPeerMtlsConfig) -> Result<Self, RaftError> {
        Self::bind_with_mtls("127.0.0.1:0".parse().unwrap(), mtls)
    }

    /// Bind a specific socket address with peer mTLS 1.3 enabled.
    pub fn bind_with_mtls(
        bind_addr: SocketAddr,
        mtls: RaftPeerMtlsConfig,
    ) -> Result<Self, RaftError> {
        let (event_tx, event_rx) = mpsc::channel::<ActorEvent<S>>();
        let rpc_tx = event_tx.clone();
        let transport = TcpTransport::bind_with_mtls(bind_addr, mtls, move |rpc| {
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

    /// Returns `true` if this pre-bound listener is configured for peer mTLS 1.3.
    pub fn is_mtls(&self) -> bool {
        self.transport.is_mtls()
    }

    pub(crate) fn mtls_config(&self) -> Option<&RaftPeerMtlsConfig> {
        self.transport.mtls_config()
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
    refusal_generation: Arc<AtomicU64>,
    commit_index: Arc<AtomicU64>,
    applied_index: Arc<AtomicU64>,
    stopped_at: Arc<AtomicU64>,
    snapshot_index: Arc<AtomicU64>,
    wal_sync_count: Arc<AtomicU64>,
    lease_until_ms: Arc<AtomicU64>,
    epoch: Instant,
    stopped: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl<S: StateMachine> RaftNode<S> {
    /// Spawn a Raft node with `config`, initial `state_machine`, and an optional pre-bound listener.
    pub fn spawn(
        config: RaftConfig,
        state_machine: S,
        bound: Option<BoundRaftNode<S>>,
    ) -> Result<Self, RaftError> {
        let (node, actor) = Self::build(config, state_machine, bound)?;
        *node.thread.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(thread::spawn(move || actor.run()));
        Ok(node)
    }

    fn build(
        config: RaftConfig,
        mut state_machine: S,
        bound: Option<BoundRaftNode<S>>,
    ) -> Result<(Self, RaftActor<S>), RaftError> {
        if config.node_id == 0 {
            return Err(RaftError::InvalidConfig("node_id must be >= 1".into()));
        }
        if config.lease_reads && config.lease_margin_ms < MIN_LEASE_MARGIN_MS {
            return Err(RaftError::InvalidConfig(format!(
                "lease_margin_ms must be >= {MIN_LEASE_MARGIN_MS} with lease_reads"
            )));
        }
        config
            .initial_config
            .validate()
            .map_err(|e| RaftError::InvalidConfig(e.to_string()))?;

        let BoundRaftNode {
            addr,
            mut transport,
            event_tx,
            event_rx,
        } = match bound {
            Some(b) => {
                if config.peer_mtls.is_some() && !b.transport.is_mtls() {
                    return Err(RaftError::InvalidConfig(
                        "RaftConfig::peer_mtls is set but pre-bound BoundRaftNode was bound without mTLS; use BoundRaftNode::bind_with_mtls / bind_ephemeral_with_mtls".into(),
                    ));
                }
                b
            }
            None => match config.peer_mtls.clone() {
                Some(mtls) => BoundRaftNode::bind_ephemeral_with_mtls(mtls)?,
                None => BoundRaftNode::bind_ephemeral()?,
            },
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
            if let Some(ref snap) = recovered.snapshot {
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
            lease_reads: config.lease_reads,
            lease_margin_ms: config.lease_margin_ms,
            rng_seed,
            snapshot_chunk_bytes: config.snapshot_chunk_bytes,
        };

        let mut core = RaftCore::new(core_cfg, config.initial_config, recovered, 0);
        core.on_snapshot_restored(
            core.snapshot_index(),
            state_machine.stopped_at(),
            &mut Vec::new(),
        )?;

        let committed_cfg = core.committed_config();
        register_config_peers(
            &mut transport,
            config.node_id,
            core.config(),
            &committed_cfg,
        );

        let partition = transport.partition_handle();
        let role_bits = Arc::new(AtomicU64::new(role_to_u64(core.role())));
        let leader_id = Arc::new(AtomicU64::new(core.leader_id().unwrap_or(0)));
        let current_term = Arc::new(AtomicU64::new(core.current_term().0));
        let refusal_generation = Arc::new(AtomicU64::new(0));
        let commit_index = Arc::new(AtomicU64::new(core.commit_index()));
        let stopped_at = Arc::new(AtomicU64::new(core.stopped_at.unwrap_or(0)));
        let applied_index = Arc::new(AtomicU64::new(core.applied_index()));
        let snapshot_index = Arc::new(AtomicU64::new(core.persisted_snapshot_index()));
        let lease_until_ms = Arc::new(AtomicU64::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let epoch = Instant::now();

        let actor_state_dir = if config.durability == WalDurability::InMemory {
            None
        } else {
            config.state_dir.clone()
        };

        let actor = RaftActor {
            transport_commit_index: core.commit_index(),
            core,
            sm: state_machine,
            transport,
            wal_writer,
            state_dir: actor_state_dir,
            durability: config.durability,
            event_tx: event_tx.clone(),
            event_rx,
            epoch,
            next_read_req_id: 1,
            next_async_snap_seq: 1,
            batch_waiters: HashMap::new(),
            conf_waiters: HashMap::new(),
            read_waiters: HashMap::new(),
            compact_waiters: Vec::new(),
            deferred_compacts: Vec::new(),
            in_flight_compaction: None,
            prewritten_snapshots: HashMap::new(),
            pending_transfer: None,
            fatal_error: None,
            role_bits: Arc::clone(&role_bits),
            leader_id: Arc::clone(&leader_id),
            current_term: Arc::clone(&current_term),
            refusal_generation: Arc::clone(&refusal_generation),
            commit_index: Arc::clone(&commit_index),
            stopped_at: Arc::clone(&stopped_at),
            applied_index: Arc::clone(&applied_index),
            snapshot_index: Arc::clone(&snapshot_index),
            wal_sync_count: Arc::clone(&wal_sync_count),
            lease_until_ms: Arc::clone(&lease_until_ms),
            stopped: Arc::clone(&stopped),
        };

        let node = Self {
            node_id: config.node_id,
            local_addr: addr,
            default_timeout: config.default_timeout,
            event_tx,
            partition,
            role_bits,
            leader_id,
            current_term,
            refusal_generation,
            commit_index,
            applied_index,
            stopped_at,
            snapshot_index,
            wal_sync_count,
            lease_until_ms,
            epoch,
            stopped,
            thread: Mutex::new(None),
        };
        Ok((node, actor))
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

    /// First entry the local state machine could not apply, if any.
    pub fn stopped_at(&self) -> Option<u64> {
        match self.stopped_at.load(Ordering::Acquire) {
            0 => None,
            index => Some(index),
        }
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

    /// See [`ReplicatedLog::has_lease`].
    pub fn has_lease(&self) -> bool {
        let until = self.lease_until_ms.load(Ordering::Acquire);
        !self.is_stopped() && (self.epoch.elapsed().as_millis() as u64) < until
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

    /// Queue a batch of payloads onto the actor without waiting for commit.
    ///
    /// Two submissions made sequentially (from one thread or under a lock) are drained and
    /// appended to the Raft log in that order whenever both are accepted. A submission whose
    /// `expected_term` is not the actor's term when it is drained is refused before append.
    pub fn submit_batch(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: LeaderTerm,
    ) -> Result<PendingProposal, RaftError> {
        self.submit(payloads, Some(expected_term), None)
    }

    /// Number of proposals this node refused before append for a cause of their own.
    pub fn refusal_generation(&self) -> u64 {
        self.refusal_generation.load(Ordering::Acquire)
    }

    fn submit(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: Option<LeaderTerm>,
        unless_refused_since: Option<u64>,
    ) -> Result<PendingProposal, RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        if payloads.is_empty() {
            return Ok(PendingProposal::ready(Ok(Vec::new())));
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::ProposeBatch {
                payloads,
                expected_term,
                unless_refused_since,
                reply: reply_tx,
            }))
            .map_err(|_| RaftError::NodeStopped)?;
        Ok(PendingProposal {
            inner: PendingProposalInner::Queued {
                reply_rx,
                current_term: Arc::clone(&self.current_term),
                default_timeout: self.default_timeout,
            },
        })
    }

    pub fn propose_batch_with_timeout(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: Option<LeaderTerm>,
        timeout: Duration,
    ) -> Result<Vec<CommitReceipt>, RaftError> {
        self.submit(payloads, expected_term, None)?
            .wait_timeout(timeout)
    }

    fn outcome_unknown(&self) -> RaftError {
        RaftError::OutcomeUnknown {
            leader_hint: None,
            current_term: LeaderTerm(self.current_term.load(Ordering::Acquire)),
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
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.outcome_unknown()),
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
        let func: StateQueryFn<S> = Box::new(move |state| {
            let _ = tx.send(state.map(f));
        });
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::QueryState { func }))
            .map_err(|_| RaftError::NodeStopped)?;
        match rx.recv_timeout(self.default_timeout) {
            Ok(val) => val,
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

    /// Perform a Raft §3.10 planned leadership transfer (issue #426).
    ///
    /// Stops accepting new client proposals on this leader, revokes any active local leader lease
    /// before sending `TimeoutNow`, catches `target` (or the most caught-up voter when `None`) up
    /// to `last_log_index`, and sends `TimeoutNow` so the target campaigns immediately without
    /// waiting for an election timeout (skipping PreVote and voters' leader-lease check).
    ///
    /// Returns `Ok(new_leader_id)` once this node observes another leader, or `Err(RaftError::Timeout)`
    /// if `timeout` elapses first (aborting the transfer and resuming proposals if still leader).
    pub fn transfer_leadership(
        &self,
        target: Option<NodeId>,
        timeout: Duration,
    ) -> Result<NodeId, RaftError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RaftError::NodeStopped);
        }
        let deadline = Instant::now() + timeout;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(NodeCmd::TransferLeadership {
                target,
                deadline,
                reply: reply_tx,
            }))
            .map_err(|_| RaftError::NodeStopped)?;
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .saturating_add(Duration::from_millis(50));
        match reply_rx.recv_timeout(wait) {
            Ok(res) => res,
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

    fn submit_batch(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: LeaderTerm,
    ) -> Result<PendingProposal, RaftError> {
        RaftNode::submit_batch(self, payloads, expected_term)
    }

    fn refusal_generation(&self) -> u64 {
        RaftNode::refusal_generation(self)
    }

    fn submit_batch_unless_refused_since(
        &self,
        payloads: Vec<Vec<u8>>,
        expected_term: LeaderTerm,
        unless_refused_since: Option<u64>,
    ) -> Result<PendingProposal, RaftError> {
        self.submit(payloads, Some(expected_term), unless_refused_since)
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

    fn has_lease(&self) -> bool {
        RaftNode::has_lease(self)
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

struct DeferredCompact {
    up_to_index: u64,
    reply: mpsc::SyncSender<Result<(), RaftError>>,
}

struct QueuedPropose {
    payloads: Vec<Vec<u8>>,
    expected_term: Option<LeaderTerm>,
    unless_refused_since: Option<u64>,
    reply: mpsc::SyncSender<Result<Vec<CommitReceipt>, RaftError>>,
}

struct InFlightCompaction {
    reply: mpsc::SyncSender<Result<(), RaftError>>,
    handle: JoinHandle<()>,
}

struct PendingTransfer {
    deadline: Instant,
    reply: mpsc::SyncSender<Result<NodeId, RaftError>>,
}

struct RaftActor<S: StateMachine> {
    core: RaftCore,
    transport_commit_index: u64,
    sm: S,
    transport: TcpTransport,
    wal_writer: Option<WalWriter>,
    state_dir: Option<PathBuf>,
    durability: WalDurability,
    event_tx: mpsc::Sender<ActorEvent<S>>,
    event_rx: mpsc::Receiver<ActorEvent<S>>,
    epoch: Instant,

    next_read_req_id: u64,
    next_async_snap_seq: u64,
    batch_waiters: HashMap<u64, BatchWaiterSlot>,
    conf_waiters: HashMap<u64, ConfWaiter>,
    read_waiters: HashMap<u64, mpsc::SyncSender<Result<u64, RaftError>>>,
    compact_waiters: Vec<CompactWaiter>,
    deferred_compacts: Vec<DeferredCompact>,
    in_flight_compaction: Option<InFlightCompaction>,
    prewritten_snapshots: HashMap<u64, PrewrittenSnapshot>,
    pending_transfer: Option<PendingTransfer>,
    fatal_error: Option<RaftError>,

    role_bits: Arc<AtomicU64>,
    leader_id: Arc<AtomicU64>,
    current_term: Arc<AtomicU64>,
    refusal_generation: Arc<AtomicU64>,
    commit_index: Arc<AtomicU64>,
    applied_index: Arc<AtomicU64>,
    stopped_at: Arc<AtomicU64>,
    snapshot_index: Arc<AtomicU64>,
    wal_sync_count: Arc<AtomicU64>,
    lease_until_ms: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
}

impl<S: StateMachine> RaftActor<S> {
    #[inline]
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn publish_status(&self) {
        let role = if self.stopped.load(Ordering::Acquire) {
            Role::Follower
        } else {
            self.core.role()
        };
        self.role_bits.store(role_to_u64(role), Ordering::Release);
        self.leader_id
            .store(self.core.leader_id().unwrap_or(0), Ordering::Release);
        self.current_term
            .store(self.core.current_term().0, Ordering::Release);
        self.commit_index
            .store(self.core.commit_index(), Ordering::Release);
        self.applied_index
            .store(self.core.applied_index(), Ordering::Release);
        self.snapshot_index
            .store(self.core.persisted_snapshot_index(), Ordering::Release);
        let lease = match role {
            Role::Leader => self.core.lease_until_ms().unwrap_or(0),
            _ => 0,
        };
        self.lease_until_ms.store(lease, Ordering::Release);
        self.stopped_at
            .store(self.core.stopped_at.unwrap_or(0), Ordering::Release);
        if let Some(w) = &self.wal_writer {
            self.wal_sync_count.store(w.sync_count(), Ordering::Relaxed);
        }
    }

    fn run(mut self) {
        let mut effects = Vec::with_capacity(64);
        let mut drained = Vec::with_capacity(64);
        let mut pending_acks = Vec::with_capacity(16);
        let mut pending_rpcs = Vec::with_capacity(64);
        let mut pending_async_compacts = Vec::with_capacity(2);
        let mut queued_proposes = Vec::with_capacity(32);
        let mut other_cmds = Vec::with_capacity(16);

        let mut shutdown = false;
        let mut hard_kill = false;

        while !shutdown && !hard_kill && self.fatal_error.is_none() {
            let now = self.now_ms();
            let deadline = self.core.next_deadline_ms();
            let mut wait = Duration::from_millis(deadline.saturating_sub(now));
            if let Some(ref transfer) = self.pending_transfer {
                wait = wait.min(transfer.deadline.saturating_duration_since(Instant::now()));
            }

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
            pending_async_compacts.clear();
            queued_proposes.clear();
            other_cmds.clear();

            for ev in drained.drain(..) {
                match ev {
                    ActorEvent::WalAck(ack) => pending_acks.push(ack),
                    ActorEvent::Rpc(rpc) => pending_rpcs.push(rpc),
                    ActorEvent::AsyncCompactDone(done) => pending_async_compacts.push(done),
                    ActorEvent::Cmd(cmd) => match cmd {
                        NodeCmd::Shutdown => shutdown = true,
                        NodeCmd::Kill => {
                            hard_kill = true;
                            break;
                        }
                        NodeCmd::ProposeBatch {
                            payloads,
                            expected_term,
                            unless_refused_since,
                            reply,
                        } => queued_proposes.push(QueuedPropose {
                            payloads,
                            expected_term,
                            unless_refused_since,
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
                        self.try_run_deferred_compacts(&mut effects);
                    }
                    Err(err) => {
                        self.fatal_error = Some(err);
                        break;
                    }
                }
            }
            if self.fatal_error.is_some() {
                break;
            }

            // 2. Process inbound Raft RPCs.
            for rpc in pending_rpcs.drain(..) {
                self.core.handle_rpc(rpc, now, &mut effects);
            }
            self.drain_effects(now, &mut effects);
            if self.fatal_error.is_some() {
                break;
            }

            // 2b. Process completed off-loop snapshot compactions (after inbound RPCs so any
            //     superseding `InstallSnapshot` advances `snapshot_index` first).
            for done in pending_async_compacts.drain(..) {
                self.handle_async_compact_done(done, &mut effects);
                self.drain_effects(now, &mut effects);
                if self.fatal_error.is_some() {
                    break;
                }
            }
            if self.fatal_error.is_some() {
                break;
            }

            // 3. Coalesce all pending client proposals into bounded RaftCore batches & WAL group-commits.
            if !queued_proposes.is_empty() {
                let batch = std::mem::take(&mut queued_proposes);
                self.handle_coalesced_proposals(batch, now, &mut effects);
                self.drain_effects(now, &mut effects);
                if self.fatal_error.is_some() {
                    break;
                }
            }

            // 4. Process other commands (ReadIndex, ConfChange, Compact, Replay, Queries).
            for cmd in other_cmds.drain(..) {
                self.handle_other_cmd(cmd, now, &mut effects);
                self.drain_effects(now, &mut effects);
                if self.fatal_error.is_some() {
                    break;
                }
            }
            if self.fatal_error.is_some() {
                break;
            }

            // 5. Advance timers.
            let now_tick = self.now_ms();
            self.core.tick(now_tick, &mut effects);
            self.drain_effects(now_tick, &mut effects);
            self.check_pending_transfer();
            self.publish_status();
        }

        // Teardown: fail any still-pending waiters (including queued proposals/cmds drained
        // on the final loop iteration when halting on a fatal WAL/snapshot error).
        let fatal = self.fatal_error.take();
        let exit_err = fatal.clone().unwrap_or(RaftError::NodeStopped);
        self.fail_proposal_waiters(RaftError::OutcomeUnknown {
            leader_hint: None,
            current_term: self.core.current_term(),
        });
        for p in queued_proposes.drain(..) {
            let _ = p.reply.send(Err(exit_err.clone()));
        }
        for cmd in other_cmds.drain(..) {
            fail_unprocessed_cmd(cmd, exit_err.clone());
        }
        let in_flight_compaction = self.in_flight_compaction.take();
        self.prewritten_snapshots.clear();
        pending_async_compacts.clear();

        if hard_kill || fatal.is_some() {
            if let Some(mut w) = self.wal_writer.take() {
                w.abort_immediate();
            }
        } else if let Some(mut w) = self.wal_writer.take() {
            w.shutdown_graceful();
        }
        self.transport.shutdown();
        if let Some(c) = in_flight_compaction {
            let _ = c.handle.join();
            // Drain any trailing `AsyncCompactDone` events so their `TempSnapshotFile` guards
            // unlink temporary files before waking the caller or returning from `shutdown()`.
            while self.event_rx.try_recv().is_ok() {}
            self.stopped.store(true, Ordering::Release);
            self.publish_status();
            let _ = c.reply.send(Err(exit_err.clone()));
        } else {
            // Drain any trailing `AsyncCompactDone` events so their `TempSnapshotFile` guards
            // unlink temporary files before `shutdown()` / `Drop` returns.
            while self.event_rx.try_recv().is_ok() {}
            self.stopped.store(true, Ordering::Release);
            self.publish_status();
        }
        self.fail_all_waiters(exit_err);
    }

    fn handle_coalesced_proposals(
        &mut self,
        proposals: Vec<QueuedPropose>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if !self.core.is_leader() || self.core.is_transferring_leadership() {
            let err = RaftError::NotLeader {
                leader_hint: self
                    .core
                    .lead_transferee()
                    .or_else(|| self.core.leader_id()),
                current_term: self.core.current_term(),
            };
            self.refusal_generation
                .fetch_add(proposals.len() as u64, Ordering::Release);
            for p in proposals {
                let _ = p.reply.send(Err(err.clone()));
            }
            return;
        }

        let cur_term = self.core.current_term();
        let mut flat_payloads = Vec::new();
        let mut accepted: Vec<(usize, BatchReplyTx)> = Vec::with_capacity(proposals.len());
        let mut chunk_bytes = 0usize;

        for p in proposals {
            if let Some(exp) = p.expected_term
                && exp != cur_term
            {
                self.refusal_generation.fetch_add(1, Ordering::Release);
                let _ = p.reply.send(Err(RaftError::StaleLeaderTerm {
                    expected: exp,
                    actual: cur_term,
                }));
                continue;
            }
            if p.unless_refused_since
                .is_some_and(|g| g != self.refusal_generation.load(Ordering::Relaxed))
            {
                // Not counted: the refusal it follows from already was.
                let _ = p.reply.send(Err(RaftError::NotLeader {
                    leader_hint: self.core.leader_id(),
                    current_term: cur_term,
                }));
                continue;
            }
            let count = p.payloads.len();
            if count == 0 {
                let _ = p.reply.send(Ok(Vec::new()));
                continue;
            }
            if let Some(bad) = p.payloads.iter().find(|pl| pl.len() > MAX_PROPOSAL_BYTES) {
                self.refusal_generation.fetch_add(1, Ordering::Release);
                let _ = p.reply.send(Err(RaftError::Wire(format!(
                    "proposal payload {} bytes exceeds MAX_PROPOSAL_BYTES ({MAX_PROPOSAL_BYTES})",
                    bad.len()
                ))));
                continue;
            }
            let req_bytes: usize = p
                .payloads
                .iter()
                .map(|pl| 22usize.saturating_add(pl.len()))
                .fold(0usize, usize::saturating_add);
            if !flat_payloads.is_empty()
                && chunk_bytes.saturating_add(req_bytes) > MAX_APPEND_ENTRIES_BYTES
            {
                let payloads_chunk = std::mem::take(&mut flat_payloads);
                let accepted_chunk = std::mem::take(&mut accepted);
                chunk_bytes = 0;
                self.submit_coalesced_chunk(
                    cur_term,
                    payloads_chunk,
                    accepted_chunk,
                    now_ms,
                    effects,
                );
            }
            chunk_bytes = chunk_bytes.saturating_add(req_bytes);
            flat_payloads.extend(p.payloads);
            accepted.push((count, p.reply));
        }

        if !flat_payloads.is_empty() {
            self.submit_coalesced_chunk(cur_term, flat_payloads, accepted, now_ms, effects);
        }
    }

    fn submit_coalesced_chunk(
        &mut self,
        cur_term: LeaderTerm,
        flat_payloads: Vec<Vec<u8>>,
        accepted: Vec<(usize, BatchReplyTx)>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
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
                self.refusal_generation
                    .fetch_add(accepted.len() as u64, Ordering::Release);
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
                self.execute_or_defer_compact(up_to_index, reply, effects);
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
                func(match self.core.stopped_at {
                    Some(index) => Err(RaftError::StateMachineStopped(index)),
                    None => Ok(&self.sm),
                });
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
            NodeCmd::TransferLeadership {
                target,
                deadline,
                reply,
            } => {
                if self.pending_transfer.is_some() {
                    let _ = reply.send(Err(RaftError::InvalidConfig(
                        "leadership transfer already in progress".to_owned(),
                    )));
                    return;
                }
                match self.core.start_transfer_leadership(target, now_ms, effects) {
                    Ok(_) => {
                        // Revoke local leader lease BEFORE `drain_effects` transmits `TimeoutNow`.
                        self.lease_until_ms.store(0, Ordering::Release);
                        self.pending_transfer = Some(PendingTransfer { deadline, reply });
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            NodeCmd::ProposeBatch { .. } | NodeCmd::Shutdown | NodeCmd::Kill => {}
        }
    }

    fn execute_or_defer_compact(
        &mut self,
        up_to_index: u64,
        reply: mpsc::SyncSender<Result<(), RaftError>>,
        effects: &mut Vec<RaftEffect>,
    ) {
        if let Some(index) = self.core.stopped_at {
            let _ = reply.send(Err(RaftError::StateMachineStopped(index)));
            return;
        }
        let applied = self.core.applied_index();
        let persisted = self.core.persisted_index();
        if up_to_index <= self.core.snapshot_index() {
            self.reply_once_snapshot_durable(up_to_index, reply);
            return;
        }
        if self.in_flight_compaction.is_some() {
            let _ = reply.send(Err(RaftError::Snapshot(
                "snapshot compaction already in progress".into(),
            )));
            return;
        }
        // Under async WAL durability (Fdatasync/WriteOnly), a leader can commit and
        // apply entries via two followers slightly before its own local WAL sync
        // completes (`applied > persisted`). Defer compaction until `on_persisted`
        // catches up rather than spuriously failing!
        if applied > persisted {
            if self.wal_writer.is_some() {
                self.deferred_compacts
                    .push(DeferredCompact { up_to_index, reply });
                return;
            }
            let _ = reply.send(Err(RaftError::Snapshot(format!(
                "cannot compact before applied entries are durable (applied={applied}, persisted={persisted})"
            ))));
            return;
        }
        let max_safe = applied.min(persisted);
        if max_safe <= self.core.snapshot_index() {
            self.reply_once_snapshot_durable(max_safe, reply);
            return;
        }

        // Off-loop / non-blocking snapshot path: capture cheap state handle + exact
        // `(snap_index, snap_term, membership, hard_state)` on the Raft loop thread, then
        // run serialization + CRC32 + `raft.snap.*.tmp` write/fsync on a background thread.
        if let Some(encode_fn) = self.sm.begin_async_snapshot() {
            let snap_index = applied;
            let Some((snap_term, snap_config)) = self.core.snapshot_meta_at(snap_index) else {
                let _ = reply.send(Err(RaftError::Snapshot(format!(
                    "cannot compact to index {snap_index}: metadata unavailable (snapshot_index={})",
                    self.core.snapshot_index()
                ))));
                return;
            };
            let hard_state = HardState {
                term: self.core.current_term(),
                voted_for: self.core.voted_for(),
            };
            let disk_target = self.state_dir.as_ref().map(|dir| {
                let seq = self.next_async_snap_seq;
                self.next_async_snap_seq += 1;
                (
                    async_snapshot_tmp_path(dir, snap_index, snap_term, seq),
                    self.durability,
                )
            });
            let tx = self.event_tx.clone();
            let handle = thread::spawn(move || {
                let result = (|| -> Result<AsyncCompactPayload, RaftError> {
                    let raw = encode_fn();
                    if raw.len() > MAX_TOTAL_SNAPSHOT_BYTES {
                        return Err(RaftError::Snapshot(format!(
                            "snapshot payload {} bytes exceeds MAX_TOTAL_SNAPSHOT_BYTES ({MAX_TOTAL_SNAPSHOT_BYTES})",
                            raw.len()
                        )));
                    }
                    let data: Arc<[u8]> = Arc::from(raw);
                    let prewritten = if let Some((tmp_path, durability)) = disk_target {
                        let tmp_file = TempSnapshotFile::new(tmp_path);
                        let snap = Snapshot {
                            last_included_index: snap_index,
                            last_included_term: snap_term,
                            config: snap_config,
                            data: Arc::clone(&data),
                        };
                        let bytes_written = write_snapshot_streaming_to_path(
                            tmp_file.path().unwrap(),
                            durability,
                            &snap,
                            hard_state,
                        )?;
                        Some(PrewrittenSnapshot {
                            tmp_file,
                            bytes_written,
                        })
                    } else {
                        None
                    };
                    Ok(AsyncCompactPayload { data, prewritten })
                })();
                let _ = tx.send(ActorEvent::AsyncCompactDone(AsyncCompactDone {
                    snap_index,
                    result,
                }));
            });
            self.in_flight_compaction = Some(InFlightCompaction { reply, handle });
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

    fn handle_async_compact_done(&mut self, done: AsyncCompactDone, effects: &mut Vec<RaftEffect>) {
        let Some(in_flight) = self.in_flight_compaction.take() else {
            return;
        };
        let _ = in_flight.handle.join();

        let AsyncCompactPayload { data, prewritten } = match done.result {
            Ok(p) => p,
            Err(err) => {
                let _ = in_flight.reply.send(Err(err));
                return;
            }
        };

        // If a newer snapshot (e.g., via `InstallSnapshot` from a new leader) was installed
        // while this off-loop compaction ran, discard the stale result cleanly. Drop
        // `prewritten` strictly BEFORE waking the caller so the temp file is unlinked before
        // `compact_up_to()` returns.
        if done.snap_index <= self.core.snapshot_index() {
            drop(prewritten);
            self.reply_once_snapshot_durable(done.snap_index, in_flight.reply);
            return;
        }

        let prev_effects_len = effects.len();
        match self.core.compact(done.snap_index, data, effects) {
            Ok(false) => {
                drop(prewritten);
                let _ = in_flight.reply.send(Ok(()));
            }
            Ok(true) => {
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
                    if let Some(prewritten) = prewritten {
                        self.prewritten_snapshots.insert(pid, prewritten);
                    }
                    self.compact_waiters.push(CompactWaiter {
                        persist_id: pid,
                        reply: in_flight.reply,
                    });
                } else {
                    drop(prewritten);
                    let _ = in_flight.reply.send(Ok(()));
                }
            }
            Err(err) => {
                drop(prewritten);
                let _ = in_flight.reply.send(Err(err));
            }
        }
    }

    fn reply_once_snapshot_durable(
        &mut self,
        index: u64,
        reply: mpsc::SyncSender<Result<(), RaftError>>,
    ) {
        if self.core.persisted_snapshot_index() < index
            && let Some(persist_id) = self.core.in_flight_snapshot_persist(index)
        {
            self.compact_waiters
                .push(CompactWaiter { persist_id, reply });
            return;
        }
        self.publish_status();
        let _ = reply.send(Ok(()));
    }

    fn try_run_deferred_compacts(&mut self, effects: &mut Vec<RaftEffect>) {
        if self.deferred_compacts.is_empty()
            || self.core.applied_index() > self.core.persisted_index()
        {
            return;
        }
        let pending = std::mem::take(&mut self.deferred_compacts);
        for req in pending {
            self.execute_or_defer_compact(req.up_to_index, req.reply, effects);
        }
    }

    fn send_rpc_or_halt(&mut self, to: NodeId, mut rpc: RaftRpc) -> bool {
        if let RaftRpc::TimeoutNow { term, .. } = rpc {
            if term != self.core.current_term()
                || !self.core.is_leader()
                || self.core.lead_transferee() != Some(to)
            {
                return true;
            }
            if self.core.peer_stopped(to) {
                self.core.abort_transfer_leadership();
                self.publish_status();
                if let Some(pending) = self.pending_transfer.take() {
                    let _ = pending.reply.send(Err(RaftError::InvalidConfig(format!(
                        "transfer target {to} state machine has stopped"
                    ))));
                }
                return true;
            }
            // Guarantee the atomic leader lease is revoked before TimeoutNow hits the socket
            // (covers both explicit and automatic transfers).
            self.lease_until_ms.store(0, Ordering::Release);
        }
        // A WAL acknowledgement can release a reply built before the local stop or restore.
        if let RaftRpc::AppendEntriesResp { stopped, .. } = &mut rpc {
            *stopped = self.core.stopped_at.is_some();
        }
        match rpc.encode_frame() {
            Ok(frame) => {
                self.transport.send_frame(to, frame);
                true
            }
            Err(err) => {
                self.fatal_error = Some(RaftError::Wire(err.to_string()));
                false
            }
        }
    }

    fn broadcast_rpc_or_halt(&mut self, targets: &[NodeId], rpc: &RaftRpc) -> bool {
        match rpc.encode_frame() {
            Ok(frame) => {
                let shared = Arc::new(frame);
                for &pid in targets {
                    self.transport.send_shared_frame(pid, Arc::clone(&shared));
                }
                true
            }
            Err(err) => {
                self.fatal_error = Some(RaftError::Wire(err.to_string()));
                false
            }
        }
    }

    fn register_active_peers(&mut self) {
        let committed_cfg = self.core.committed_config();
        register_config_peers(
            &mut self.transport,
            self.core.id(),
            self.core.config(),
            &committed_cfg,
        );
    }

    fn reconcile_peer_writers(&mut self) {
        let my_id = self.core.id();
        let committed_cfg = self.core.committed_config();
        let current_cfg = self.core.config();
        register_config_peers(&mut self.transport, my_id, current_cfg, &committed_cfg);
        let registered = self.transport.registered_peer_ids();
        for pid in registered {
            if pid != my_id
                && !committed_cfg.is_voter(pid)
                && !committed_cfg.is_learner(pid)
                && !current_cfg.is_voter(pid)
                && !current_cfg.is_learner(pid)
            {
                self.transport.unregister_peer(pid);
            }
        }
    }

    fn drain_effects(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        let mut next_round = Vec::new();
        let mut need_peer_reconcile = false;
        while !effects.is_empty() && self.fatal_error.is_none() {
            let current = std::mem::take(effects);
            for eff in current {
                match eff {
                    RaftEffect::SendRpc { to, rpc } => {
                        if !self.send_rpc_or_halt(to, rpc) {
                            effects.clear();
                            return;
                        }
                    }
                    RaftEffect::BroadcastRpc { targets, rpc } => {
                        if !self.broadcast_rpc_or_halt(&targets, &rpc) {
                            effects.clear();
                            return;
                        }
                    }
                    RaftEffect::Persist(req) => {
                        let pid = req.persist_id;
                        let prewritten = self.prewritten_snapshots.remove(&pid);
                        if let Some(writer) = &self.wal_writer {
                            let res = match prewritten {
                                Some(pw) => writer.enqueue_prewritten_snapshot(
                                    req,
                                    pw.tmp_file,
                                    pw.bytes_written,
                                ),
                                None => writer.enqueue(req),
                            };
                            if let Err(err) = res {
                                self.fatal_error = Some(err);
                                effects.clear();
                                return;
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
                            self.try_run_deferred_compacts(&mut next_round);
                            for imm in immediate {
                                match imm {
                                    RaftEffect::SendRpc { to, rpc } => {
                                        if !self.send_rpc_or_halt(to, rpc) {
                                            effects.clear();
                                            return;
                                        }
                                    }
                                    RaftEffect::BroadcastRpc { targets, rpc } => {
                                        if !self.broadcast_rpc_or_halt(&targets, &rpc) {
                                            effects.clear();
                                            return;
                                        }
                                    }
                                    other => next_round.push(other),
                                }
                            }
                        }
                    }
                    RaftEffect::InstallLocalSnapshot(snap) => {
                        // Validate and restore the state machine BEFORE processing the
                        // subsequent `Persist(snap)` effect so corrupt or wrong-shard
                        // snapshots are NEVER persisted and NEVER ACKed with `success: true`.
                        if let Err(e) = self.sm.restore_snapshot(&snap.data) {
                            self.fatal_error = Some(RaftError::Snapshot(e));
                            effects.clear();
                            return;
                        }
                        if let Err(err) = self.core.on_snapshot_restored(
                            snap.last_included_index,
                            self.sm.stopped_at(),
                            &mut next_round,
                        ) {
                            self.fatal_error = Some(err);
                            effects.clear();
                            return;
                        }
                        need_peer_reconcile = true;
                        self.fail_waiters_up_to(snap.last_included_index);
                    }
                    RaftEffect::ApplyCommitted {
                        mut up_to_index,
                        entries,
                    } => {
                        if self.core.stopped_at.is_some() {
                            continue;
                        }
                        let mut ready_batch_replies = Vec::new();
                        let mut ready_conf_replies = Vec::new();

                        for entry in entries {
                            let response = match entry.kind {
                                EntryKind::Normal => {
                                    self.sm.apply(entry.index, entry.term, &entry.payload)
                                }
                                EntryKind::Noop => {
                                    self.sm.on_leader_noop(entry.term);
                                    continue;
                                }
                                EntryKind::ConfChange => {
                                    if let Some(w) = self.conf_waiters.remove(&entry.index) {
                                        if w.term == entry.term {
                                            ready_conf_replies.push((w.reply, Ok(entry.index)));
                                        } else {
                                            ready_conf_replies.push((
                                                w.reply,
                                                Err(RaftError::NotLeader {
                                                    leader_hint: self.core.leader_id(),
                                                    current_term: self.core.current_term(),
                                                }),
                                            ));
                                        }
                                    }
                                    continue;
                                }
                            };
                            if let Some(index) = self.sm.stopped_at() {
                                if index != entry.index {
                                    self.fatal_error = Some(RaftError::StateMachine(format!(
                                        "stopped_at reported {index} after entry {}",
                                        entry.index
                                    )));
                                    up_to_index = entry.index - 1;
                                } else {
                                    self.core.on_state_machine_stopped(
                                        index,
                                        now_ms,
                                        &mut next_round,
                                    );
                                }
                                break;
                            }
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
                                        ready_batch_replies.push((tx, Ok(out)));
                                    }
                                } else if let Some(tx) = guard.reply.take() {
                                    let leader_hint = self.core.leader_id();
                                    let current_term = self.core.current_term();
                                    let err = if guard.remaining < guard.receipts.len() {
                                        RaftError::OutcomeUnknown {
                                            leader_hint,
                                            current_term,
                                        }
                                    } else {
                                        RaftError::NotLeader {
                                            leader_hint,
                                            current_term,
                                        }
                                    };
                                    ready_batch_replies.push((tx, Err(err)));
                                }
                            }
                        }
                        self.core.on_applied(up_to_index, &mut next_round);
                        // Publish updated commit/applied/term atomics BEFORE waking any
                        // client waiter so `last_index()` / `applied_index()` are immediately
                        // consistent upon `propose()` / `conf_change()` return.
                        self.publish_status();
                        if let Some(index) = self.core.stopped_at {
                            self.fail_proposal_waiters(RaftError::StateMachineStopped(index));
                        }
                        for (tx, res) in ready_batch_replies {
                            let _ = tx.send(res);
                        }
                        for (tx, res) in ready_conf_replies {
                            let _ = tx.send(res);
                        }
                        if self.fatal_error.is_some() {
                            return;
                        }
                    }
                    RaftEffect::CompleteReadIndex { req_id, result } => {
                        self.publish_status();
                        if let Some(tx) = self.read_waiters.remove(&req_id) {
                            let _ = tx.send(match self.core.stopped_at {
                                Some(index) => Err(RaftError::StateMachineStopped(index)),
                                None => result,
                            });
                        }
                    }
                    RaftEffect::ConfigChanged(_) => {
                        self.register_active_peers();
                        need_peer_reconcile = true;
                    }
                    RaftEffect::LeadershipLost {
                        leader_hint,
                        current_term,
                    } => {
                        // Before the Persist that carries any vote this step-down allows.
                        self.lease_until_ms.store(0, Ordering::Release);
                        self.fail_proposal_waiters(RaftError::OutcomeUnknown {
                            leader_hint,
                            current_term,
                        });
                    }
                }
            }
            std::mem::swap(effects, &mut next_round);
        }
        let commit_index = self.core.commit_index();
        if need_peer_reconcile
            || (commit_index != self.transport_commit_index
                && self.transport_commit_index < self.core.last_config_index())
        {
            self.reconcile_peer_writers();
        }
        self.transport_commit_index = commit_index;
    }

    fn resolve_compact_waiters(&mut self, persist_id: u64, res: Result<(), RaftError>) {
        if self.compact_waiters.is_empty() {
            return;
        }
        self.publish_status();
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
        for d in self.deferred_compacts.drain(..) {
            let _ = d.reply.send(Err(err.clone()));
        }
    }

    fn fail_waiters_up_to(&mut self, max_index: u64) {
        let err = RaftError::OutcomeUnknown {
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

    fn check_pending_transfer(&mut self) {
        let Some(ref pending) = self.pending_transfer else {
            return;
        };
        if self.core.role() != Role::Leader
            && let Some(new_leader) = self.core.leader_id()
            && new_leader != self.core.id()
        {
            self.publish_status();
            if let Some(p) = self.pending_transfer.take() {
                let _ = p.reply.send(Ok(new_leader));
            }
            return;
        }
        if Instant::now() >= pending.deadline {
            self.core.abort_transfer_leadership();
            self.publish_status();
            if let Some(p) = self.pending_transfer.take() {
                let _ = p.reply.send(Err(RaftError::Timeout));
            }
        }
    }

    fn fail_all_waiters(&mut self, err: RaftError) {
        self.fail_proposal_waiters(err.clone());
        for (_, tx) in self.read_waiters.drain() {
            let _ = tx.send(Err(err.clone()));
        }
        if let Some(p) = self.pending_transfer.take() {
            let _ = p.reply.send(Err(err.clone()));
        }
        self.fail_all_compact_waiters(err);
    }
}

fn fail_unprocessed_cmd<S: StateMachine>(cmd: NodeCmd<S>, err: RaftError) {
    match cmd {
        NodeCmd::ProposeBatch { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        NodeCmd::ReadIndex { reply } => {
            let _ = reply.send(Err(err));
        }
        NodeCmd::ReplayFrom { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        NodeCmd::CompactUpTo { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        NodeCmd::ConfChange { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        NodeCmd::CheckLearnerCaughtUp { reply, .. } => {
            let _ = reply.send(false);
        }
        NodeCmd::TransferLeadership { reply, .. } => {
            let _ = reply.send(Err(err));
        }
        NodeCmd::QueryState { .. }
        | NodeCmd::GetMembership { .. }
        | NodeCmd::Shutdown
        | NodeCmd::Kill => {}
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

fn register_config_peers(
    transport: &mut TcpTransport,
    my_id: NodeId,
    current_cfg: &ClusterConfig,
    committed_cfg: &ClusterConfig,
) {
    for &(pid, addr) in &current_cfg.addrs {
        if pid != my_id && (current_cfg.is_voter(pid) || current_cfg.is_learner(pid)) {
            transport.register_peer(pid, addr);
        }
    }
    for &(pid, addr) in &committed_cfg.addrs {
        if pid != my_id
            && (committed_cfg.is_voter(pid) || committed_cfg.is_learner(pid))
            && !current_cfg.is_voter(pid)
            && !current_cfg.is_learner(pid)
        {
            transport.register_peer(pid, addr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_up_to_waits_for_a_snapshot_write_in_flight() {
        let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let cluster = ClusterConfig {
            voters: vec![1],
            learners: Vec::new(),
            addrs: vec![(1, bound.addr)],
        };
        let config = RaftConfig::new(1, cluster, WalDurability::InMemory, None);
        let step_ms = config.election_timeout_max_ms;
        let (node, mut actor) = RaftNode::build(config, NoopStateMachine, Some(bound)).unwrap();

        // A lone voter elects itself; in-memory durability acknowledges inside `drain_effects`.
        let mut effects = Vec::new();
        let mut now_ms = 0;
        while actor.core.applied_index() == 0 {
            now_ms += step_ms;
            assert!(now_ms <= 20 * step_ms, "lone voter never applied an entry");
            actor.core.tick(now_ms, &mut effects);
            actor.drain_effects(now_ms, &mut effects);
        }
        let index = actor.core.applied_index();
        assert_eq!(actor.core.persisted_index(), index);

        // Compact without draining: the snapshot write stays in flight.
        assert!(actor.core.compact(index, Vec::new(), &mut effects).unwrap());
        let persist_id = actor.core.in_flight_snapshot_persist(index).unwrap();
        assert_eq!(actor.core.snapshot_index(), index);
        assert_eq!(actor.core.persisted_snapshot_index(), 0);

        let (exact_tx, exact_rx) = mpsc::sync_channel(1);
        actor.execute_or_defer_compact(index, exact_tx, &mut effects);
        let (beyond_tx, beyond_rx) = mpsc::sync_channel(1);
        actor.execute_or_defer_compact(u64::MAX, beyond_tx, &mut effects);
        assert!(exact_rx.try_recv().is_err(), "answered before the write");
        assert!(beyond_rx.try_recv().is_err(), "answered before the write");
        assert_eq!(node.snapshot_index(), 0);

        actor
            .core
            .on_persisted(PersistAck { persist_id }, now_ms, &mut effects);
        actor.resolve_compact_waiters(persist_id, Ok(()));
        assert_eq!(exact_rx.try_recv().unwrap(), Ok(()));
        assert_eq!(beyond_rx.try_recv().unwrap(), Ok(()));
        assert_eq!(node.snapshot_index(), index);
    }

    fn take_queued_proposes<S: StateMachine>(actor: &mut RaftActor<S>) -> Vec<QueuedPropose> {
        let mut proposes = Vec::new();
        while let Ok(ev) = actor.event_rx.try_recv() {
            if let ActorEvent::Cmd(NodeCmd::ProposeBatch {
                payloads,
                expected_term,
                unless_refused_since,
                reply,
            }) = ev
            {
                proposes.push(QueuedPropose {
                    payloads,
                    expected_term,
                    unless_refused_since,
                    reply,
                });
            }
        }
        proposes
    }

    fn drain_queued_proposes<S: StateMachine>(
        actor: &mut RaftActor<S>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        let proposes = take_queued_proposes(actor);
        actor.handle_coalesced_proposals(proposes, now_ms, effects);
        actor.drain_effects(now_ms, effects);
    }

    #[test]
    fn submit_batch_preserves_submission_order() {
        let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let cluster = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let config = RaftConfig::new(1, cluster, WalDurability::InMemory, None);
        let node = RaftNode::spawn(config, NoopStateMachine, Some(bound)).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !node.is_leader() {
            assert!(Instant::now() < deadline, "lone voter never became leader");
            thread::sleep(Duration::from_millis(5));
        }

        let term = node.leader_term();
        let first = node
            .submit_batch(vec![b"first-a".to_vec(), b"first-b".to_vec()], term)
            .unwrap();
        let second = node.submit_batch(vec![b"second".to_vec()], term).unwrap();

        let r1 = first.wait().unwrap();
        let r2 = second.wait().unwrap();
        assert_eq!(r1.len(), 2);
        assert_eq!(r2.len(), 1);
        assert_eq!(r1[0].index + 1, r1[1].index);
        assert_eq!(r1[1].index + 1, r2[0].index);

        let replayed = node.replay_from(r1[0].index).unwrap();
        let payloads: Vec<&[u8]> = replayed.iter().map(|e| e.payload.as_slice()).collect();
        assert_eq!(
            payloads,
            vec![
                b"first-a".as_slice(),
                b"first-b".as_slice(),
                b"second".as_slice()
            ]
        );
        node.shutdown();
    }

    /// One drain that holds more than `MAX_APPEND_ENTRIES_BYTES` of proposals is appended in
    /// several chunks. The chunks keep the order of submission and every submission gets the
    /// receipt of its own entry.
    #[test]
    fn submit_batch_keeps_order_across_the_chunks_of_one_drain() {
        let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let cluster = ClusterConfig::voters_only(vec![(1, bound.addr)]);
        let config = RaftConfig::new(1, cluster, WalDurability::InMemory, None);
        let step_ms = config.election_timeout_max_ms;
        let (node, mut actor) = RaftNode::build(config, NoopStateMachine, Some(bound)).unwrap();

        let mut effects = Vec::new();
        let mut now_ms = 0;
        while actor.core.applied_index() == 0 {
            now_ms += step_ms;
            assert!(now_ms <= 20 * step_ms, "lone voter never applied an entry");
            actor.core.tick(now_ms, &mut effects);
            actor.drain_effects(now_ms, &mut effects);
        }

        // Three of these fit in one chunk and a fourth does not: seven make three chunks.
        let len = MAX_APPEND_ENTRIES_BYTES / 3 - 64;
        let term = actor.core.current_term();
        let pending: Vec<PendingProposal> = (0..7u8)
            .map(|i| node.submit_batch(vec![vec![i; len]], term).unwrap())
            .collect();
        let proposes = take_queued_proposes(&mut actor);
        assert_eq!(proposes.len(), 7);
        actor.handle_coalesced_proposals(proposes, now_ms, &mut effects);
        let appends = effects
            .iter()
            .filter(|e| matches!(e, RaftEffect::Persist(_)))
            .count();
        assert_eq!(appends, 3, "seven proposals of {len} bytes in one drain");
        actor.drain_effects(now_ms, &mut effects);

        let indices: Vec<u64> = pending
            .into_iter()
            .map(|p| {
                let receipts = p.wait_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(receipts.len(), 1);
                receipts[0].index
            })
            .collect();
        assert!(
            indices.windows(2).all(|w| w[0] + 1 == w[1]),
            "receipts out of submission order: {indices:?}"
        );
        for (i, &index) in indices.iter().enumerate() {
            let entry = actor.core.entry_at(index).expect("entry in the log");
            assert_eq!(entry.payload.len(), len);
            assert_eq!(
                entry.payload[0], i as u8,
                "entry {index} holds another payload"
            );
        }
    }

    #[test]
    fn submit_batch_reports_not_leader_stale_term_transfer_stopped_and_leadership_loss() {
        // 1. Follower rejects pre-append with NotLeader; stopped node rejects at submit_batch.
        let b1 = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let b2 = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let cluster = ClusterConfig::voters_only(vec![(1, b1.addr), (2, b2.addr)]);
        let mut config = RaftConfig::new(1, cluster.clone(), WalDurability::InMemory, None);
        config.default_timeout = Duration::from_millis(5);
        let (node, mut actor) = RaftNode::build(config, NoopStateMachine, Some(b1)).unwrap();

        let mut effects = Vec::new();
        let follower_pending = node
            .submit_batch(vec![b"x".to_vec()], actor.core.current_term())
            .unwrap();
        drain_queued_proposes(&mut actor, 0, &mut effects);
        assert!(matches!(
            follower_pending.wait(),
            Err(RaftError::NotLeader { .. })
        ));

        // 2. Elect node 1 as leader in a 2-node cluster (peer 2 votes, then stays silent so
        //    entries append locally on leader 1 without committing yet).
        let step_ms = 500;
        let mut now_ms = step_ms;
        actor.core.tick(now_ms, &mut effects);
        actor.drain_effects(now_ms, &mut effects);
        let pre_term = LeaderTerm(actor.core.current_term().0 + 1);
        actor.core.handle_rpc(
            RaftRpc::PreVoteResp {
                from: 2,
                term: pre_term,
                vote_granted: true,
            },
            now_ms,
            &mut effects,
        );
        actor.drain_effects(now_ms, &mut effects);
        let elect_term = actor.core.current_term();
        actor.core.handle_rpc(
            RaftRpc::RequestVoteResp {
                from: 2,
                term: elect_term,
                vote_granted: true,
            },
            now_ms,
            &mut effects,
        );
        actor.drain_effects(now_ms, &mut effects);
        assert_eq!(actor.core.role(), Role::Leader);

        // 3. Stale expected_term is rejected pre-append with StaleLeaderTerm.
        let stale = node
            .submit_batch(vec![b"stale".to_vec()], LeaderTerm(elect_term.0 + 1))
            .unwrap();
        drain_queued_proposes(&mut actor, now_ms, &mut effects);
        assert!(matches!(
            stale.wait(),
            Err(RaftError::StaleLeaderTerm { expected, actual })
                if expected == LeaderTerm(elect_term.0 + 1) && actual == elect_term
        ));

        // 4. Two valid proposals append in order without committing yet (peer 2 silent).
        let p1 = node
            .submit_batch(vec![b"in-flight-1".to_vec()], elect_term)
            .unwrap();
        let p2 = node
            .submit_batch(vec![b"in-flight-2".to_vec()], elect_term)
            .unwrap();
        drain_queued_proposes(&mut actor, now_ms, &mut effects);

        // The receive deadline returns the same pending proposal. Step 7 resolves it.
        let pending = node
            .submit_batch(vec![b"timeout".to_vec()], elect_term)
            .unwrap();
        drain_queued_proposes(&mut actor, now_ms, &mut effects);
        let mut kept = pending
            .wait_or_keep()
            .expect_err("still waiting for the second voter");
        assert!(kept.poll().is_none());

        // 6. Leadership transfer in progress rejects new submissions pre-append with NotLeader.
        actor
            .core
            .start_transfer_leadership(Some(2), now_ms, &mut effects)
            .unwrap();
        actor.drain_effects(now_ms, &mut effects);
        let before_transfer = node.refusal_generation();
        let during_transfer = node
            .submit_batch(vec![b"transfer".to_vec()], elect_term)
            .unwrap();
        drain_queued_proposes(&mut actor, now_ms, &mut effects);
        assert!(matches!(
            during_transfer.wait(),
            Err(RaftError::NotLeader { .. })
        ));

        // 6b. The transfer is abandoned: the node leads on in the same term and appends the
        //     next submission pinned to it, although the one before was refused.
        actor.core.abort_transfer_leadership();
        let log_end_before = actor.core.last_log_index();
        assert_eq!(node.refusal_generation(), before_transfer + 1);
        let dependent = node
            .submit_batch_unless_refused_since(
                vec![b"dependent".to_vec()],
                elect_term,
                Some(before_transfer),
            )
            .unwrap();
        drain_queued_proposes(&mut actor, now_ms, &mut effects);
        assert!(matches!(dependent.wait(), Err(RaftError::NotLeader { .. })));
        assert_eq!(actor.core.last_log_index(), log_end_before);
        // A refusal for a dependency is not counted, so one that read the count after the
        // transfer's refusal and before this one is accepted.
        let after_abort = node
            .submit_batch_unless_refused_since(
                vec![b"after-abort".to_vec()],
                elect_term,
                Some(before_transfer + 1),
            )
            .unwrap();
        drain_queued_proposes(&mut actor, now_ms, &mut effects);
        assert!(matches!(
            after_abort.wait_timeout(Duration::from_millis(5)),
            Err(RaftError::Timeout)
        ));
        assert_eq!(actor.core.last_log_index(), log_end_before + 1);

        // 7. Losing leadership after append resolves previously-appended waiters with OutcomeUnknown.
        now_ms += 10;
        actor.core.handle_rpc(
            RaftRpc::AppendEntries {
                term: LeaderTerm(elect_term.0 + 1),
                leader_id: 2,
                prev_log_index: 0,
                prev_log_term: LeaderTerm(0),
                entries: Vec::new(),
                leader_commit: 0,
                read_ctx: 0,
            },
            now_ms,
            &mut effects,
        );
        actor.drain_effects(now_ms, &mut effects);
        assert!(matches!(p1.wait(), Err(RaftError::OutcomeUnknown { .. })));
        assert!(matches!(p2.wait(), Err(RaftError::OutcomeUnknown { .. })));
        assert!(matches!(
            kept.poll(),
            Some(Err(RaftError::OutcomeUnknown { .. }))
        ));

        // 8. Dropping the actor before processing resolves queued handle as OutcomeUnknown,
        //    and subsequent submit_batch after stop/drop returns NodeStopped immediately.
        let orphan = node
            .submit_batch(vec![b"orphan".to_vec()], elect_term)
            .unwrap();
        drop(actor);
        assert!(matches!(
            orphan.wait(),
            Err(RaftError::OutcomeUnknown { .. })
        ));
        assert!(matches!(
            node.submit_batch(vec![b"after-drop".to_vec()], elect_term),
            Err(RaftError::NodeStopped)
        ));
        node.stopped.store(true, Ordering::Release);
        assert!(matches!(
            node.submit_batch(vec![b"stopped".to_vec()], elect_term),
            Err(RaftError::NodeStopped)
        ));
        drop(b2);
    }
}

#[cfg(test)]
mod raft_stop_tests;
