#![forbid(unsafe_code)]

//! Arm A Raft consensus node actor:
//! - Full leader election (`RequestVote` with log up-to-date check & randomized timeout)
//! - Pipelined `AppendEntries` with Probe/Replicate states and O(1)-RTT conflict hints
//! - Group-commit batch coalescing overlapping local WAL write/fdatasync with follower TCP replication
//! - `LeaderTerm` fencing on proposals and commits
//! - Log compaction and `InstallSnapshot` catch-up preserving `RequestId -> JobId` dedup state
//! - Dynamic single-server membership change (AddLearner -> PromoteLearner -> RemoveVoter)

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{LeaderTerm, ShardId};
use spike_common::{
    BatchApplyOutcome, DurabilityMode, HardStateRecord, ShardStateMachine, WalFile, now_unix_ms,
};

use crate::transport::TcpTransport;
use crate::wire::{ClusterConfig, EntryKind, LogEntry, NodeId, RaftMessage};

/// Shared timing parameters matching all benchmark arms.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(30);
pub const ELECTION_TIMEOUT_MIN_MS: u64 = 120;
pub const ELECTION_TIMEOUT_MAX_MS: u64 = 240;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Role {
    Follower,
    Candidate,
    Leader,
}

#[derive(Clone, Debug)]
pub enum ProposalError {
    NotLeader {
        leader_hint: Option<NodeId>,
        current_term: LeaderTerm,
    },
    StaleLeaderTerm {
        expected: LeaderTerm,
        actual: LeaderTerm,
    },
    ConfigChangeInProgress,
    InvalidConfig(String),
    NodeStopped,
}

#[derive(Clone, Debug)]
pub enum MembershipAction {
    AddLearner { id: NodeId, addr: SocketAddr },
    PromoteLearner { id: NodeId },
    RemoveVoter { id: NodeId },
}

pub(crate) enum ActorEvent {
    Rpc(RaftMessage),
    Cmd(ClientCmd),
}

pub(crate) enum ClientCmd {
    Propose {
        payload: Vec<u8>,
        expected_term: Option<LeaderTerm>,
        collect_items: bool,
        reply: mpsc::SyncSender<Result<BatchApplyOutcome, ProposalError>>,
    },
    ChangeMembership {
        action: MembershipAction,
        reply: mpsc::SyncSender<Result<u64, ProposalError>>,
    },
    SnapshotState {
        reply: mpsc::SyncSender<ShardStateMachine>,
    },
    WaitLearnerCaughtUp {
        learner_id: NodeId,
        target_index: u64,
        reply: mpsc::SyncSender<bool>,
    },
    Shutdown,
}

/// Public handle to a running Raft node.
pub struct RaftNodeHandle {
    pub id: NodeId,
    pub addr: SocketAddr,
    event_tx: mpsc::Sender<ActorEvent>,
    role_bits: Arc<AtomicU64>,
    leader_id: Arc<AtomicU64>,
    current_term: Arc<AtomicU64>,
    commit_index: Arc<AtomicU64>,
    killed: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Pre-bound node endpoint (ephemeral TCP port + event inbox) so multi-node clusters
/// can discover all ephemeral ports before launching Raft actors.
pub struct BoundNode {
    pub addr: SocketAddr,
    pub(crate) transport: TcpTransport,
    pub(crate) event_tx: mpsc::Sender<ActorEvent>,
    pub(crate) event_rx: mpsc::Receiver<ActorEvent>,
}

impl BoundNode {
    pub fn bind() -> std::io::Result<Self> {
        let (event_tx, event_rx) = mpsc::channel::<ActorEvent>();
        let rpc_tx = event_tx.clone();
        let transport = TcpTransport::bind(move |msg| rpc_tx.send(ActorEvent::Rpc(msg)).is_ok())?;
        let addr = transport.local_addr();
        Ok(Self {
            addr,
            transport,
            event_tx,
            event_rx,
        })
    }
}

impl RaftNodeHandle {
    pub fn spawn(
        id: NodeId,
        shard_id: ShardId,
        durability: DurabilityMode,
        wal_path: Option<PathBuf>,
        initial_config: ClusterConfig,
        bound: Option<BoundNode>,
    ) -> std::io::Result<Self> {
        let BoundNode {
            addr,
            mut transport,
            event_tx,
            event_rx,
        } = match bound {
            Some(b) => b,
            None => BoundNode::bind()?,
        };
        for &(pid, paddr) in &initial_config.addrs {
            if pid != id {
                transport.register_peer(pid, paddr);
            }
        }

        let wal = WalFile::open(durability, wal_path.as_deref())?;

        let role_bits = Arc::new(AtomicU64::new(0));
        let leader_id = Arc::new(AtomicU64::new(0));
        let current_term = Arc::new(AtomicU64::new(0));
        let commit_index = Arc::new(AtomicU64::new(0));
        let killed = Arc::new(AtomicBool::new(false));

        let actor = RaftActor::new(
            id,
            shard_id,
            initial_config,
            transport,
            wal,
            event_rx,
            Arc::clone(&role_bits),
            Arc::clone(&leader_id),
            Arc::clone(&current_term),
            Arc::clone(&commit_index),
            Arc::clone(&killed),
        );

        let handle = thread::spawn(move || actor.run());
        Ok(Self {
            id,
            addr,
            event_tx,
            role_bits,
            leader_id,
            current_term,
            commit_index,
            killed,
            thread: Mutex::new(Some(handle)),
        })
    }

    pub fn is_leader(&self) -> bool {
        !self.killed.load(Ordering::Acquire) && self.role_bits.load(Ordering::Acquire) == 2
    }

    pub fn leader_hint(&self) -> Option<NodeId> {
        let v = self.leader_id.load(Ordering::Acquire);
        if v == 0 { None } else { Some(v) }
    }

    pub fn current_term(&self) -> LeaderTerm {
        LeaderTerm(self.current_term.load(Ordering::Acquire))
    }

    pub fn commit_index(&self) -> u64 {
        self.commit_index.load(Ordering::Acquire)
    }

    pub fn is_killed(&self) -> bool {
        self.killed.load(Ordering::Acquire)
    }

    /// Submit a batch payload to this node; resolves once quorum-committed and applied.
    pub fn propose(
        &self,
        payload: Vec<u8>,
        expected_term: Option<LeaderTerm>,
        collect_items: bool,
        timeout: Duration,
    ) -> Result<BatchApplyOutcome, ProposalError> {
        if self.killed.load(Ordering::Acquire) {
            return Err(ProposalError::NodeStopped);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(ClientCmd::Propose {
                payload,
                expected_term,
                collect_items,
                reply: reply_tx,
            }))
            .map_err(|_| ProposalError::NodeStopped)?;
        reply_rx
            .recv_timeout(timeout)
            .unwrap_or(Err(ProposalError::NodeStopped))
    }

    /// Propose a single-server dynamic membership change on this leader.
    pub fn change_membership(
        &self,
        action: MembershipAction,
        timeout: Duration,
    ) -> Result<u64, ProposalError> {
        if self.killed.load(Ordering::Acquire) {
            return Err(ProposalError::NodeStopped);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(ClientCmd::ChangeMembership {
                action,
                reply: reply_tx,
            }))
            .map_err(|_| ProposalError::NodeStopped)?;
        reply_rx
            .recv_timeout(timeout)
            .unwrap_or(Err(ProposalError::NodeStopped))
    }

    /// Check whether `learner_id` has caught up to at least `target_index`.
    pub fn is_learner_caught_up(&self, learner_id: NodeId, target_index: u64) -> bool {
        if self.killed.load(Ordering::Acquire) {
            return false;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .event_tx
            .send(ActorEvent::Cmd(ClientCmd::WaitLearnerCaughtUp {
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

    /// Read a clone of the node's current applied `ShardStateMachine` for verification.
    pub fn state_machine_snapshot(&self) -> Option<ShardStateMachine> {
        if self.killed.load(Ordering::Acquire) {
            return None;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.event_tx
            .send(ActorEvent::Cmd(ClientCmd::SnapshotState {
                reply: reply_tx,
            }))
            .ok()?;
        reply_rx.recv_timeout(Duration::from_secs(2)).ok()
    }

    /// Immediately kill this node and tear down all sockets (simulates hard crash).
    pub fn kill(&self) {
        if self.killed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.role_bits.store(0, Ordering::Release);
        let _ = self.event_tx.send(ActorEvent::Cmd(ClientCmd::Shutdown));
        if let Some(h) = self.thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for RaftNodeHandle {
    fn drop(&mut self) {
        self.kill();
    }
}

type QueuedProposal = (
    Vec<u8>,
    Option<LeaderTerm>,
    bool,
    mpsc::SyncSender<Result<BatchApplyOutcome, ProposalError>>,
);

struct PeerProgress {
    next_index: u64,
    match_index: u64,
    probe_mode: bool,
    inflight_rpcs: usize,
    last_send: Instant,
}

enum PendingWaiter {
    Propose {
        term: u64,
        collect_items: bool,
        reply: mpsc::SyncSender<Result<BatchApplyOutcome, ProposalError>>,
    },
    Config {
        term: u64,
        reply: mpsc::SyncSender<Result<u64, ProposalError>>,
    },
}

struct RaftActor {
    id: NodeId,
    role: Role,
    current_term: u64,
    voted_for: Option<NodeId>,
    leader_id: Option<NodeId>,

    // Compactable log: entries[0] has index == base_index + 1.
    base_index: u64,
    base_term: u64,
    log: VecDeque<LogEntry>,
    persisted_index: u64,

    commit_index: u64,
    last_applied: u64,

    // Effective cluster config (updated immediately on Config append per Raft §6)
    // and last committed config (base for reverting on truncation).
    config: ClusterConfig,
    base_config: ClusterConfig,
    last_config_index: u64,

    // Election state
    votes_granted: HashSet<NodeId>,
    election_deadline: Instant,
    last_heartbeat_sent: Instant,
    rng_state: u64,

    // Leader replication progress per peer
    peers: HashMap<NodeId, PeerProgress>,
    waiters: HashMap<u64, PendingWaiter>,
    leader_noop_committed: bool,

    // State machine & WAL & transport
    sm: ShardStateMachine,
    wal: WalFile,
    transport: TcpTransport,
    event_rx: mpsc::Receiver<ActorEvent>,

    // Published lock-free status atomics
    role_bits: Arc<AtomicU64>,
    leader_id_atomic: Arc<AtomicU64>,
    term_atomic: Arc<AtomicU64>,
    commit_atomic: Arc<AtomicU64>,
    killed: Arc<AtomicBool>,
}

impl RaftActor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: NodeId,
        shard_id: ShardId,
        initial_config: ClusterConfig,
        transport: TcpTransport,
        wal: WalFile,
        event_rx: mpsc::Receiver<ActorEvent>,
        role_bits: Arc<AtomicU64>,
        leader_id_atomic: Arc<AtomicU64>,
        term_atomic: Arc<AtomicU64>,
        commit_atomic: Arc<AtomicU64>,
        killed: Arc<AtomicBool>,
    ) -> Self {
        // Deterministic-per-node seed mixed with current time so nodes stagger elections.
        let mut seed = (id.wrapping_mul(0x9E37_79B9_7F4A_7C15))
            ^ ((shard_id as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9))
            ^ now_unix_ms();
        if seed == 0 {
            seed = 0x1234_5678_9ABC_DEF0;
        }
        let mut actor = Self {
            id,
            role: Role::Follower,
            current_term: 0,
            voted_for: None,
            leader_id: None,
            base_index: 0,
            base_term: 0,
            log: VecDeque::with_capacity(4096),
            persisted_index: 0,
            commit_index: 0,
            last_applied: 0,
            config: initial_config.clone(),
            base_config: initial_config,
            last_config_index: 0,
            votes_granted: HashSet::new(),
            election_deadline: Instant::now(),
            last_heartbeat_sent: Instant::now(),
            rng_state: seed,
            peers: HashMap::new(),
            waiters: HashMap::new(),
            leader_noop_committed: false,
            sm: ShardStateMachine::new(shard_id),
            wal,
            transport,
            event_rx,
            role_bits,
            leader_id_atomic,
            term_atomic,
            commit_atomic,
            killed,
        };
        actor.reset_election_deadline();
        actor
    }

    fn next_rand_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn reset_election_deadline(&mut self) {
        let span = ELECTION_TIMEOUT_MAX_MS - ELECTION_TIMEOUT_MIN_MS;
        let offset = self.next_rand_u64() % (span + 1);
        self.election_deadline =
            Instant::now() + Duration::from_millis(ELECTION_TIMEOUT_MIN_MS + offset);
    }

    fn last_log_index(&self) -> u64 {
        self.base_index + self.log.len() as u64
    }

    fn last_log_term(&self) -> u64 {
        self.log.back().map_or(self.base_term, |e| e.term)
    }

    fn term_at(&self, index: u64) -> Option<u64> {
        if index == self.base_index {
            return Some(self.base_term);
        }
        if index < self.base_index {
            return None;
        }
        let offset = (index - self.base_index - 1) as usize;
        self.log.get(offset).map(|e| e.term)
    }

    fn publish_status(&self) {
        let rb = match self.role {
            Role::Follower => 0,
            Role::Candidate => 1,
            Role::Leader => 2,
        };
        self.role_bits.store(rb, Ordering::Release);
        self.leader_id_atomic
            .store(self.leader_id.unwrap_or(0), Ordering::Release);
        self.term_atomic.store(self.current_term, Ordering::Release);
        self.commit_atomic
            .store(self.commit_index, Ordering::Release);
    }

    fn persist_hard_state(&mut self) {
        let _ = self.wal.write_hard_state(HardStateRecord {
            term: self.current_term,
            voted_for: self.voted_for.unwrap_or(0),
            commit: self.commit_index,
        });
    }

    fn run(mut self) {
        // Unified single-channel event loop: wakes instantaneously on either TCP RPC
        // or client proposal, and sleeps cleanly until the next timer deadline when idle.
        let mut shutdown = false;
        let mut queued_proposals = Vec::with_capacity(64);
        let mut pending_rpcs = Vec::with_capacity(64);

        while !shutdown && !self.killed.load(Ordering::Acquire) {
            let now = Instant::now();
            let next_timer = match self.role {
                Role::Leader => self.last_heartbeat_sent + HEARTBEAT_INTERVAL,
                Role::Follower | Role::Candidate => self.election_deadline,
            };
            let wait = next_timer.saturating_duration_since(now);

            // Wait for at least one event or timer expiry.
            let first = match self.event_rx.recv_timeout(wait) {
                Ok(ev) => Some(ev),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };

            queued_proposals.clear();
            pending_rpcs.clear();

            // Drain the first event plus all immediately ready events so concurrent
            // proposals coalesce into one group-commit batch and RPCs drain together.
            let mut drained = Vec::with_capacity(64);
            if let Some(ev) = first {
                drained.push(ev);
            }
            while let Ok(ev) = self.event_rx.try_recv() {
                drained.push(ev);
            }

            for ev in drained {
                match ev {
                    ActorEvent::Rpc(msg) => pending_rpcs.push(msg),
                    ActorEvent::Cmd(cmd) => match cmd {
                        ClientCmd::Shutdown => {
                            shutdown = true;
                            break;
                        }
                        ClientCmd::Propose {
                            payload,
                            expected_term,
                            collect_items,
                            reply,
                        } => {
                            queued_proposals.push((payload, expected_term, collect_items, reply));
                        }
                        ClientCmd::ChangeMembership { action, reply } => {
                            // Flush any pending RPCs before processing config change.
                            for msg in pending_rpcs.drain(..) {
                                self.handle_rpc(msg);
                            }
                            self.handle_membership_change(action, reply);
                        }
                        ClientCmd::SnapshotState { reply } => {
                            for msg in pending_rpcs.drain(..) {
                                self.handle_rpc(msg);
                            }
                            let _ = reply.send(self.sm.clone());
                        }
                        ClientCmd::WaitLearnerCaughtUp {
                            learner_id,
                            target_index,
                            reply,
                        } => {
                            for msg in pending_rpcs.drain(..) {
                                self.handle_rpc(msg);
                            }
                            let caught_up = self
                                .peers
                                .get(&learner_id)
                                .is_some_and(|p| p.match_index >= target_index);
                            let _ = reply.send(caught_up);
                        }
                    },
                }
            }

            if shutdown || self.killed.load(Ordering::Acquire) {
                break;
            }

            // Process RPCs first so leader ACKs advance commits immediately.
            for msg in pending_rpcs.drain(..) {
                self.handle_rpc(msg);
            }

            // Group-commit all coalesced proposals together.
            if !queued_proposals.is_empty() {
                let batch = std::mem::take(&mut queued_proposals);
                self.handle_propose_batch(batch);
            }

            // Check timers.
            let now = Instant::now();
            match self.role {
                Role::Leader => {
                    if now.duration_since(self.last_heartbeat_sent) >= HEARTBEAT_INTERVAL {
                        self.send_heartbeats_or_retries();
                        self.last_heartbeat_sent = now;
                    }
                }
                Role::Follower | Role::Candidate => {
                    if self.config.is_voter(self.id) && now >= self.election_deadline {
                        self.start_election();
                    }
                }
            }
        }

        self.fail_all_waiters();
        self.transport.shutdown();
    }

    fn fail_all_waiters(&mut self) {
        let hint = self.leader_id;
        let term = LeaderTerm(self.current_term);
        for (_, waiter) in self.waiters.drain() {
            match waiter {
                PendingWaiter::Propose { reply, .. } => {
                    let _ = reply.send(Err(ProposalError::NotLeader {
                        leader_hint: hint,
                        current_term: term,
                    }));
                }
                PendingWaiter::Config { reply, .. } => {
                    let _ = reply.send(Err(ProposalError::NotLeader {
                        leader_hint: hint,
                        current_term: term,
                    }));
                }
            }
        }
    }

    fn become_follower(&mut self, new_term: u64, leader: Option<NodeId>) {
        let term_changed = new_term > self.current_term;
        if term_changed {
            self.current_term = new_term;
            self.voted_for = None;
        }
        let was_leader = self.role == Role::Leader;
        self.role = Role::Follower;
        self.leader_id = leader;
        self.leader_noop_committed = false;
        self.votes_granted.clear();
        self.reset_election_deadline();
        if term_changed {
            self.persist_hard_state();
        }
        if was_leader {
            self.fail_all_waiters();
        }
        self.publish_status();
    }

    fn start_election(&mut self) {
        self.current_term += 1;
        self.role = Role::Candidate;
        self.voted_for = Some(self.id);
        self.leader_id = None;
        self.votes_granted.clear();
        self.votes_granted.insert(self.id);
        self.reset_election_deadline();
        self.persist_hard_state();
        self.publish_status();

        // Single-voter cluster wins immediately.
        if self.votes_granted.len() >= self.config.quorum_size() {
            self.become_leader();
            return;
        }

        let req = RaftMessage::RequestVote {
            term: self.current_term,
            candidate_id: self.id,
            last_log_index: self.last_log_index(),
            last_log_term: self.last_log_term(),
        };
        let frame = req.encode_frame();
        for &voter in &self.config.voters {
            if voter != self.id {
                self.transport.send_frame(voter, frame.clone());
            }
        }
    }

    fn become_leader(&mut self) {
        self.role = Role::Leader;
        self.leader_id = Some(self.id);
        self.leader_noop_committed = false;
        let next_idx = self.last_log_index() + 1;
        self.peers.clear();
        for peer in self.config.all_peers(self.id) {
            if let Some(addr) = self.config.addr_of(peer) {
                self.transport.register_peer(peer, addr);
            }
            self.peers.insert(
                peer,
                PeerProgress {
                    next_index: next_idx,
                    match_index: 0,
                    probe_mode: true,
                    inflight_rpcs: 0,
                    last_send: Instant::now(),
                },
            );
        }

        // Raft §5.4.2 / §8: append a Noop entry in the new term immediately.
        let noop_index = self.last_log_index() + 1;
        let noop = LogEntry {
            term: self.current_term,
            index: noop_index,
            kind: EntryKind::Noop,
            payload: Vec::new(),
        };
        self.log.push_back(noop);
        self.last_heartbeat_sent = Instant::now();
        self.publish_status();

        // Replicate to peers in parallel with our own WAL persist.
        self.broadcast_new_entries(noop_index);
        let _ = self
            .wal
            .append_batch(std::iter::once((self.current_term, noop_index, &[][..])));
        self.persisted_index = noop_index;
        self.advance_commit();
    }

    fn handle_propose_batch(&mut self, proposals: Vec<QueuedProposal>) {
        if self.role != Role::Leader {
            let err = ProposalError::NotLeader {
                leader_hint: self.leader_id,
                current_term: LeaderTerm(self.current_term),
            };
            for (_, _, _, reply) in proposals {
                let _ = reply.send(Err(err.clone()));
            }
            return;
        }

        let first_new_index = self.last_log_index() + 1;
        let mut appended = 0usize;

        for (payload, expected_term, collect_items, reply) in proposals {
            if let Some(exp) = expected_term
                && exp.0 != self.current_term
            {
                let _ = reply.send(Err(ProposalError::StaleLeaderTerm {
                    expected: exp,
                    actual: LeaderTerm(self.current_term),
                }));
                continue;
            }
            let idx = self.last_log_index() + 1;
            self.log.push_back(LogEntry {
                term: self.current_term,
                index: idx,
                kind: EntryKind::Normal,
                payload,
            });
            self.waiters.insert(
                idx,
                PendingWaiter::Propose {
                    term: self.current_term,
                    collect_items,
                    reply,
                },
            );
            appended += 1;
        }

        if appended == 0 {
            return;
        }

        let last_new_index = self.last_log_index();

        // 1. Dispatch pipelined AppendEntries to followers FIRST so TCP + follower fdatasync
        //    overlaps with the leader's own WAL write + fdatasync!
        self.broadcast_new_entries(first_new_index);
        self.last_heartbeat_sent = Instant::now();

        // 2. Coalesce ALL appended entries into ONE WAL write + single fdatasync!
        let start_off = (first_new_index - self.base_index - 1) as usize;
        let wal_iter = self
            .log
            .iter()
            .skip(start_off)
            .map(|e| (e.term, e.index, e.payload.as_slice()));
        let _ = self.wal.append_batch(wal_iter);
        self.persisted_index = last_new_index;

        // 3. Advance commit if single-voter or if any fast follower reply already landed.
        self.advance_commit();
    }

    fn handle_membership_change(
        &mut self,
        action: MembershipAction,
        reply: mpsc::SyncSender<Result<u64, ProposalError>>,
    ) {
        if self.role != Role::Leader {
            let _ = reply.send(Err(ProposalError::NotLeader {
                leader_hint: self.leader_id,
                current_term: LeaderTerm(self.current_term),
            }));
            return;
        }
        // Raft §6: at most one uncommitted membership change in flight at a time.
        if self.last_config_index > self.commit_index {
            let _ = reply.send(Err(ProposalError::ConfigChangeInProgress));
            return;
        }

        let mut next_cfg = self.config.clone();
        match action {
            MembershipAction::AddLearner { id, addr } => {
                if next_cfg.is_voter(id) || next_cfg.is_learner(id) {
                    let _ = reply.send(Err(ProposalError::InvalidConfig(format!(
                        "node {id} already in cluster"
                    ))));
                    return;
                }
                next_cfg.learners.push(id);
                next_cfg.addrs.retain(|&(nid, _)| nid != id);
                next_cfg.addrs.push((id, addr));
            }
            MembershipAction::PromoteLearner { id } => {
                if !next_cfg.is_learner(id) {
                    let _ = reply.send(Err(ProposalError::InvalidConfig(format!(
                        "node {id} is not a learner"
                    ))));
                    return;
                }
                next_cfg.learners.retain(|&x| x != id);
                next_cfg.voters.push(id);
            }
            MembershipAction::RemoveVoter { id } => {
                if !next_cfg.is_voter(id) || next_cfg.voters.len() <= 1 {
                    let _ = reply.send(Err(ProposalError::InvalidConfig(format!(
                        "cannot remove voter {id}"
                    ))));
                    return;
                }
                next_cfg.voters.retain(|&x| x != id);
            }
        }

        let cfg_bytes = next_cfg.encode();
        let idx = self.last_log_index() + 1;
        self.log.push_back(LogEntry {
            term: self.current_term,
            index: idx,
            kind: EntryKind::Config,
            payload: cfg_bytes,
        });
        self.apply_config_immediately(idx, next_cfg);
        self.waiters.insert(
            idx,
            PendingWaiter::Config {
                term: self.current_term,
                reply,
            },
        );

        self.broadcast_new_entries(idx);
        let last_payload = self.log.back().unwrap().payload.as_slice();
        let _ = self
            .wal
            .append_batch(std::iter::once((self.current_term, idx, last_payload)));
        self.persisted_index = idx;
        self.advance_commit();
    }

    fn apply_config_immediately(&mut self, index: u64, cfg: ClusterConfig) {
        for &(pid, addr) in &cfg.addrs {
            if pid != self.id {
                self.transport.register_peer(pid, addr);
            }
        }
        if self.role == Role::Leader {
            for peer in cfg.all_peers(self.id) {
                self.peers.entry(peer).or_insert_with(|| PeerProgress {
                    next_index: 1,
                    match_index: 0,
                    probe_mode: true,
                    inflight_rpcs: 0,
                    last_send: Instant::now() - HEARTBEAT_INTERVAL,
                });
            }
            let active: HashSet<NodeId> = cfg.all_peers(self.id).into_iter().collect();
            self.peers.retain(|pid, _| active.contains(pid));
        }
        self.config = cfg;
        self.last_config_index = index;
    }

    fn broadcast_new_entries(&mut self, first_new_index: u64) {
        let last_idx = self.last_log_index();
        let peer_ids: Vec<NodeId> = self.peers.keys().copied().collect();

        // Fast path: encode one shared AppendEntries frame (zero-copy Arc across peers)
        // for all peers currently in Replicate mode whose `next_index == first_new_index`.
        let mut shared_frame: Option<Arc<Vec<u8>>> = None;
        let prev_index = first_new_index - 1;
        let prev_term = self.term_at(prev_index).unwrap_or(0);

        for pid in peer_ids {
            let (next_idx, probe_mode, inflight) = {
                let p = &self.peers[&pid];
                (p.next_index, p.probe_mode, p.inflight_rpcs)
            };
            if probe_mode && inflight > 0 {
                continue;
            }
            if !probe_mode && next_idx == first_new_index && inflight < 32 {
                let frame = shared_frame.get_or_insert_with(|| {
                    let start_off = (first_new_index - self.base_index - 1) as usize;
                    let count = self.log.len() - start_off;
                    let payload_hint: usize = self
                        .log
                        .iter()
                        .skip(start_off)
                        .map(|e| e.payload.len())
                        .sum();
                    Arc::new(RaftMessage::encode_append_entries_from_iter(
                        self.current_term,
                        self.id,
                        prev_index,
                        prev_term,
                        self.commit_index,
                        self.log.iter().skip(start_off),
                        count,
                        payload_hint,
                    ))
                });
                self.transport.send_shared_frame(pid, Arc::clone(frame));
                if let Some(p) = self.peers.get_mut(&pid) {
                    p.next_index = last_idx + 1;
                    p.inflight_rpcs += 1;
                    p.last_send = Instant::now();
                }
            } else {
                self.send_to_peer(pid, false);
            }
        }
    }

    fn send_heartbeats_or_retries(&mut self) {
        let peer_ids: Vec<NodeId> = self.peers.keys().copied().collect();
        for pid in peer_ids {
            self.send_to_peer(pid, true);
        }
    }

    fn send_to_peer(&mut self, pid: NodeId, force_heartbeat: bool) {
        let Some(p) = self.peers.get(&pid) else {
            return;
        };
        let next_idx = p.next_index;
        let probe_mode = p.probe_mode;

        if next_idx <= self.base_index {
            // Peer needs compacted prefix -> send InstallSnapshot!
            let snap = RaftMessage::InstallSnapshot {
                term: self.current_term,
                leader_id: self.id,
                last_included_index: self.base_index,
                last_included_term: self.base_term,
                config: self.base_config.clone(),
                data: self.sm.encode_snapshot(),
            };
            self.transport.send_frame(pid, snap.encode_frame());
            if let Some(p) = self.peers.get_mut(&pid) {
                p.last_send = Instant::now();
                p.inflight_rpcs = 1;
            }
            return;
        }

        let last_idx = self.last_log_index();
        if next_idx > last_idx && !force_heartbeat {
            return;
        }

        let prev_log_index = next_idx - 1;
        let prev_log_term = self.term_at(prev_log_index).unwrap_or(0);
        let max_entries = if probe_mode { 16 } else { 64 };
        let entries: Vec<LogEntry> = if next_idx <= last_idx {
            let start_off = (next_idx - self.base_index - 1) as usize;
            self.log
                .iter()
                .skip(start_off)
                .take(max_entries)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let sent_last = entries.last().map_or(prev_log_index, |e| e.index);

        let msg = RaftMessage::AppendEntries {
            term: self.current_term,
            leader_id: self.id,
            prev_log_index,
            prev_log_term,
            leader_commit: self.commit_index,
            entries,
        };
        self.transport.send_frame(pid, msg.encode_frame());
        if let Some(p) = self.peers.get_mut(&pid) {
            if !probe_mode && sent_last >= p.next_index {
                p.next_index = sent_last + 1;
            }
            p.inflight_rpcs = p.inflight_rpcs.saturating_add(1);
            p.last_send = Instant::now();
        }
    }

    fn handle_rpc(&mut self, msg: RaftMessage) {
        match msg {
            RaftMessage::RequestVote {
                term,
                candidate_id,
                last_log_index,
                last_log_term,
            } => {
                if term > self.current_term {
                    self.become_follower(term, None);
                }
                let up_to_date = last_log_term > self.last_log_term()
                    || (last_log_term == self.last_log_term()
                        && last_log_index >= self.last_log_index());
                let can_vote = term == self.current_term
                    && self.config.is_voter(self.id)
                    && (self.voted_for.is_none() || self.voted_for == Some(candidate_id))
                    && up_to_date;
                if can_vote {
                    self.voted_for = Some(candidate_id);
                    self.reset_election_deadline();
                    self.persist_hard_state();
                }
                let reply = RaftMessage::RequestVoteReply {
                    term: self.current_term,
                    from: self.id,
                    vote_granted: can_vote,
                };
                self.transport
                    .send_frame(candidate_id, reply.encode_frame());
            }

            RaftMessage::RequestVoteReply {
                term,
                from,
                vote_granted,
            } => {
                if term > self.current_term {
                    self.become_follower(term, None);
                    return;
                }
                if self.role == Role::Candidate
                    && term == self.current_term
                    && vote_granted
                    && self.config.is_voter(from)
                {
                    self.votes_granted.insert(from);
                    if self.votes_granted.len() >= self.config.quorum_size() {
                        self.become_leader();
                    }
                }
            }

            RaftMessage::AppendEntries {
                term,
                leader_id,
                prev_log_index,
                prev_log_term,
                leader_commit,
                entries,
            } => {
                if term < self.current_term {
                    let reply = RaftMessage::AppendEntriesReply {
                        term: self.current_term,
                        from: self.id,
                        success: false,
                        match_index: 0,
                        conflict_term: 0,
                        conflict_index: 0,
                    };
                    self.transport.send_frame(leader_id, reply.encode_frame());
                    return;
                }
                if term > self.current_term
                    || self.role != Role::Follower
                    || self.leader_id != Some(leader_id)
                {
                    self.become_follower(term, Some(leader_id));
                } else {
                    self.reset_election_deadline();
                }

                // Check log matching at prev_log_index.
                if prev_log_index < self.base_index {
                    // Already compacted past prev_log_index; tell leader our compacted base.
                    let reply = RaftMessage::AppendEntriesReply {
                        term: self.current_term,
                        from: self.id,
                        success: true,
                        match_index: self.last_log_index(),
                        conflict_term: 0,
                        conflict_index: 0,
                    };
                    self.transport.send_frame(leader_id, reply.encode_frame());
                    return;
                }

                match self.term_at(prev_log_index) {
                    None => {
                        let reply = RaftMessage::AppendEntriesReply {
                            term: self.current_term,
                            from: self.id,
                            success: false,
                            match_index: 0,
                            conflict_term: 0,
                            conflict_index: self.last_log_index() + 1,
                        };
                        self.transport.send_frame(leader_id, reply.encode_frame());
                        return;
                    }
                    Some(actual_term) if actual_term != prev_log_term => {
                        // Fast backtracking conflict hint (Raft §5.3 extended).
                        let mut first_idx = prev_log_index;
                        while first_idx > self.base_index + 1
                            && self.term_at(first_idx - 1) == Some(actual_term)
                        {
                            first_idx -= 1;
                        }
                        let reply = RaftMessage::AppendEntriesReply {
                            term: self.current_term,
                            from: self.id,
                            success: false,
                            match_index: 0,
                            conflict_term: actual_term,
                            conflict_index: first_idx,
                        };
                        self.transport.send_frame(leader_id, reply.encode_frame());
                        return;
                    }
                    Some(_) => {}
                }

                // Append new entries (truncating any conflicting suffix first).
                let mut new_start_idx: Option<u64> = None;
                let mut config_truncated = false;
                for entry in entries {
                    if entry.index <= self.base_index {
                        continue;
                    }
                    if let Some(existing_term) = self.term_at(entry.index) {
                        if existing_term != entry.term {
                            let keep_len = (entry.index - self.base_index - 1) as usize;
                            self.log.truncate(keep_len);
                            self.persisted_index = self.persisted_index.min(self.last_log_index());
                            config_truncated = true;
                        } else {
                            continue;
                        }
                    }
                    if new_start_idx.is_none() {
                        new_start_idx = Some(entry.index);
                    }
                    if entry.kind == EntryKind::Config
                        && let Ok(cfg) = ClusterConfig::decode(&entry.payload)
                    {
                        self.apply_config_immediately(entry.index, cfg);
                    }
                    self.log.push_back(entry);
                }

                if config_truncated {
                    self.rebuild_effective_config();
                }

                // Persist newly appended entries to WAL (+ fdatasync if WalFdatasync) BEFORE ACK!
                if let Some(start_idx) = new_start_idx {
                    let start_off = (start_idx - self.base_index - 1) as usize;
                    let wal_iter = self
                        .log
                        .iter()
                        .skip(start_off)
                        .map(|e| (e.term, e.index, e.payload.as_slice()));
                    let _ = self.wal.append_batch(wal_iter);
                    self.persisted_index = self.last_log_index();
                }

                let ack_index = prev_log_index.max(self.last_log_index());

                // Send AppendEntriesReply immediately after WAL persistence (before
                // applying committed entries to the follower's state machine) so the
                // leader's quorum RTT does not wait on follower state-machine work.
                let reply = RaftMessage::AppendEntriesReply {
                    term: self.current_term,
                    from: self.id,
                    success: true,
                    match_index: ack_index.min(self.last_log_index()),
                    conflict_term: 0,
                    conflict_index: 0,
                };
                self.transport.send_frame(leader_id, reply.encode_frame());

                if leader_commit > self.commit_index {
                    self.commit_index = leader_commit.min(self.last_log_index());
                    self.apply_committed();
                    self.publish_status();
                }
            }

            RaftMessage::AppendEntriesReply {
                term,
                from,
                success,
                match_index,
                conflict_term,
                conflict_index,
            } => {
                if term > self.current_term {
                    self.become_follower(term, None);
                    return;
                }
                if self.role != Role::Leader || term != self.current_term {
                    return;
                }
                let mut need_resend = false;
                let conflict_term_last = if !success && conflict_term != 0 {
                    self.last_index_of_term(conflict_term)
                } else {
                    None
                };
                if let Some(p) = self.peers.get_mut(&from) {
                    p.inflight_rpcs = p.inflight_rpcs.saturating_sub(1);
                    if success {
                        if match_index > p.match_index {
                            p.match_index = match_index;
                        }
                        if p.next_index <= p.match_index {
                            p.next_index = p.match_index + 1;
                        }
                        p.probe_mode = false;
                        if p.next_index <= self.last_log_index() {
                            need_resend = true;
                        }
                    } else {
                        // Fast rewind using conflict hint, never rewinding below match_index + 1.
                        let rewind = if conflict_term != 0 {
                            conflict_term_last.map_or(conflict_index, |idx| idx + 1)
                        } else if conflict_index > 0 {
                            conflict_index
                        } else {
                            p.next_index.saturating_sub(1).max(1)
                        };
                        let floor = p.match_index + 1;
                        p.next_index = rewind.max(floor);
                        p.probe_mode = true;
                        p.inflight_rpcs = 0;
                        need_resend = true;
                    }
                }
                if success {
                    self.advance_commit();
                }
                if need_resend {
                    self.send_to_peer(from, false);
                }
            }

            RaftMessage::InstallSnapshot {
                term,
                leader_id,
                last_included_index,
                last_included_term,
                config,
                data,
            } => {
                if term < self.current_term {
                    let reply = RaftMessage::InstallSnapshotReply {
                        term: self.current_term,
                        from: self.id,
                        success: false,
                        match_index: self.last_log_index(),
                    };
                    self.transport.send_frame(leader_id, reply.encode_frame());
                    return;
                }
                if term > self.current_term || self.role != Role::Follower {
                    self.become_follower(term, Some(leader_id));
                } else {
                    self.reset_election_deadline();
                }

                if last_included_index > self.commit_index
                    && let Ok(restored) = ShardStateMachine::decode_snapshot(&data)
                {
                    self.sm = restored;
                    self.log.clear();
                    self.base_index = last_included_index;
                    self.base_term = last_included_term;
                    self.base_config = config.clone();
                    self.config = config;
                    self.commit_index = last_included_index;
                    self.last_applied = last_included_index;
                    self.persisted_index = last_included_index;
                    for &(pid, addr) in &self.config.addrs {
                        if pid != self.id {
                            self.transport.register_peer(pid, addr);
                        }
                    }
                    self.persist_hard_state();
                    self.publish_status();
                }

                let reply = RaftMessage::InstallSnapshotReply {
                    term: self.current_term,
                    from: self.id,
                    success: true,
                    match_index: self.last_log_index(),
                };
                self.transport.send_frame(leader_id, reply.encode_frame());
            }

            RaftMessage::InstallSnapshotReply {
                term,
                from,
                success,
                match_index,
            } => {
                if term > self.current_term {
                    self.become_follower(term, None);
                    return;
                }
                if self.role != Role::Leader || term != self.current_term {
                    return;
                }
                if let Some(p) = self.peers.get_mut(&from) {
                    p.inflight_rpcs = 0;
                    if success {
                        p.match_index = p.match_index.max(match_index);
                        p.next_index = p.match_index + 1;
                        p.probe_mode = false;
                    }
                }
                self.advance_commit();
                if self
                    .peers
                    .get(&from)
                    .is_some_and(|p| p.next_index <= self.last_log_index())
                {
                    self.send_to_peer(from, false);
                }
            }
        }
    }

    fn last_index_of_term(&self, term: u64) -> Option<u64> {
        for entry in self.log.iter().rev() {
            if entry.term == term {
                return Some(entry.index);
            }
            if entry.term < term {
                break;
            }
        }
        None
    }

    fn rebuild_effective_config(&mut self) {
        let mut cfg = self.base_config.clone();
        let mut last_idx = self.base_index;
        for e in &self.log {
            if e.kind == EntryKind::Config
                && let Ok(decoded) = ClusterConfig::decode(&e.payload)
            {
                cfg = decoded;
                last_idx = e.index;
            }
        }
        self.config = cfg;
        self.last_config_index = last_idx;
    }

    fn advance_commit(&mut self) {
        if self.role != Role::Leader {
            return;
        }
        let mut voter_matches = Vec::with_capacity(self.config.voters.len());
        for &vid in &self.config.voters {
            if vid == self.id {
                voter_matches.push(self.persisted_index);
            } else {
                voter_matches.push(self.peers.get(&vid).map_or(0, |p| p.match_index));
            }
        }
        if voter_matches.is_empty() {
            return;
        }
        voter_matches.sort_unstable();
        let quorum = self.config.quorum_size();
        let quorum_idx = voter_matches[voter_matches.len() - quorum];

        // Raft §5.4.2: leader only commits entries from its own current term.
        if quorum_idx > self.commit_index && self.term_at(quorum_idx) == Some(self.current_term) {
            self.commit_index = quorum_idx;
            self.apply_committed();
            self.publish_status();

            // If we removed ourselves from voters and that Config entry committed, step down.
            if !self.config.is_voter(self.id) {
                self.become_follower(self.current_term, None);
            }
        }
    }

    fn apply_committed(&mut self) {
        let now_ms = now_unix_ms();
        while self.last_applied < self.commit_index {
            let next_idx = self.last_applied + 1;
            if next_idx <= self.base_index {
                break;
            }
            let offset = (next_idx - self.base_index - 1) as usize;
            let Some(entry) = self.log.get(offset) else {
                break;
            };
            let entry_term = entry.term;
            let entry_kind = entry.kind;

            match entry_kind {
                EntryKind::Normal => {
                    let waiter = self.waiters.remove(&next_idx);
                    let collect_items = match &waiter {
                        Some(PendingWaiter::Propose { collect_items, .. }) => *collect_items,
                        _ => false,
                    };
                    let outcome = self
                        .sm
                        .apply_create_batch(
                            next_idx,
                            LeaderTerm(entry_term),
                            &self.log[offset].payload,
                            now_ms,
                            collect_items,
                        )
                        .expect("valid committed create batch");
                    if let Some(PendingWaiter::Propose { term, reply, .. }) = waiter {
                        if term == entry_term {
                            let _ = reply.send(Ok(outcome));
                        } else {
                            let _ = reply.send(Err(ProposalError::NotLeader {
                                leader_hint: self.leader_id,
                                current_term: LeaderTerm(self.current_term),
                            }));
                        }
                    }
                }
                EntryKind::Noop => {
                    if self.role == Role::Leader && entry_term == self.current_term {
                        self.leader_noop_committed = true;
                    }
                }
                EntryKind::Config => {
                    if let Ok(cfg) = ClusterConfig::decode(&self.log[offset].payload) {
                        self.base_config = cfg;
                    }
                    if let Some(PendingWaiter::Config { term, reply }) =
                        self.waiters.remove(&next_idx)
                    {
                        if term == entry_term {
                            let _ = reply.send(Ok(next_idx));
                        } else {
                            let _ = reply.send(Err(ProposalError::NotLeader {
                                leader_hint: self.leader_id,
                                current_term: LeaderTerm(self.current_term),
                            }));
                        }
                    }
                }
            }
            self.last_applied = next_idx;
        }

        // Bound in-memory log length during sustained runs by compacting applied entries
        // (matching Arm B and Arm C's 2048-entry compaction horizon, keeping a generous tail
        // so active followers never trigger unnecessary InstallSnapshot transfers).
        const COMPACT_TRIGGER: usize = 2048;
        const KEEP_TAIL: u64 = 512;
        if self.log.len() > COMPACT_TRIGGER && self.last_applied > self.base_index + KEEP_TAIL {
            let mut new_base = self.last_applied - KEEP_TAIL;
            // On the leader, prefer not to compact past any active peer's match_index
            // unless memory exceeds 4096 entries.
            if self.role == Role::Leader
                && self.log.len() < 4096
                && let Some(min_match) = self
                    .peers
                    .values()
                    .filter(|p| p.match_index > self.base_index)
                    .map(|p| p.match_index)
                    .min()
            {
                new_base = new_base.min(min_match);
            }
            if new_base > self.base_index {
                let drop_count = (new_base - self.base_index) as usize;
                let mut new_base_term = self.base_term;
                for _ in 0..drop_count {
                    if let Some(e) = self.log.pop_front() {
                        new_base_term = e.term;
                    }
                }
                self.base_index = new_base;
                self.base_term = new_base_term;
            }
        }
    }
}
