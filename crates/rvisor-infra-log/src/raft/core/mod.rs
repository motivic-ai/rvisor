//! Pure sans-I/O Raft consensus state machine (`RaftCore`).
//!
//! Zero threads, zero sockets, zero filesystem I/O, and zero `Instant::now()`.
//! Driven purely by explicit `(now_ms: u64)` ticks, inbound RPCs, client
//! proposals/reads/reconfigs, WAL persistence acknowledgments, and applied
//! notifications — emitting explicit `Vec<RaftEffect>` so deterministic
//! simulation testing drives the EXACT production state machine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;

use rvisor_protocol::LeaderTerm;

use crate::raft::wire::{
    ClusterConfig, DEFAULT_SNAPSHOT_CHUNK_BYTES, EntryKind, LogEntry, MAX_SNAPSHOT_BYTES, NodeId,
    RaftRpc,
};

/// Default heartbeat interval in milliseconds.
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 30;
/// Default minimum election timeout in milliseconds.
pub const DEFAULT_ELECTION_TIMEOUT_MIN_MS: u64 = 120;
/// Default maximum election timeout in milliseconds.
pub const DEFAULT_ELECTION_TIMEOUT_MAX_MS: u64 = 240;
/// Default part of `election_timeout_min_ms` the leader lease leaves for clock drift and
/// millisecond rounding.
pub const DEFAULT_LEASE_MARGIN_MS: u64 = 30;
/// Millisecond rounding on the leader's send time and on a voter's receive time.
pub const MIN_LEASE_MARGIN_MS: u64 = 2;
/// Maximum pipelined `AppendEntries` RPCs in flight per peer in Replicate mode.
const MAX_INFLIGHT_RPCS: usize = 32;
/// Maximum entries sent per `AppendEntries` during Probe mode.
const PROBE_MAX_ENTRIES: usize = 16;
/// Maximum entries sent per `AppendEntries` during Replicate catch-up.
const REPLICATE_MAX_ENTRIES: usize = 64;

/// Role of a Raft replica.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Role {
    Follower,
    PreCandidate,
    Candidate,
    Leader,
}

/// Errors surfaced by `RaftCore`, `RaftNode`, and `ReplicatedLog`.
///
/// For a proposal or membership change, the variant says whether a resend can apply it twice:
///
/// - Will never commit, safe to resend: `NotLeader`, `StaleLeaderTerm`, `ConfChangeInProgress`,
///   `InvalidConfig`, `NodeStopped`, and `Wire` (payload too large).
/// - Appended, fate unknown: `OutcomeUnknown` and `Timeout`. The entry may still commit, under
///   this leader or the next. Resend only what the state machine deduplicates; otherwise read
///   the outcome back first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RaftError {
    /// The proposal is not in the log and never will be.
    NotLeader {
        leader_hint: Option<NodeId>,
        current_term: LeaderTerm,
    },
    StaleLeaderTerm {
        expected: LeaderTerm,
        actual: LeaderTerm,
    },
    /// The proposal was appended to this node's log, then the node lost leadership or stopped
    /// before learning whether it committed. It may still commit under the next leader.
    OutcomeUnknown {
        leader_hint: Option<NodeId>,
        current_term: LeaderTerm,
    },
    ConfChangeInProgress,
    InvalidConfig(String),
    /// The node was already stopped; nothing was appended.
    NodeStopped,
    /// The caller stopped waiting; the proposal may have been appended and may still commit.
    Timeout,
    Corruption(String),
    Snapshot(String),
    Io(String),
    Wire(String),
    StateMachine(String),
    /// This member cannot apply the entry at this index. A proposal answered with this error
    /// may have committed, and part of its batch may already have applied. Do not resend blindly.
    StateMachineStopped(u64),
}

impl fmt::Display for RaftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLeader {
                leader_hint,
                current_term,
            } => write!(
                f,
                "not leader (term={}, hint={leader_hint:?})",
                current_term.0
            ),
            Self::StaleLeaderTerm { expected, actual } => write!(
                f,
                "stale leader term: expected={}, actual={}",
                expected.0, actual.0
            ),
            Self::OutcomeUnknown {
                leader_hint,
                current_term,
            } => write!(
                f,
                "proposal outcome unknown: appended, then leadership was lost (term={}, hint={leader_hint:?})",
                current_term.0
            ),
            Self::ConfChangeInProgress => {
                write!(
                    f,
                    "a membership configuration change is already in progress"
                )
            }
            Self::InvalidConfig(msg) => write!(f, "invalid cluster config: {msg}"),
            Self::NodeStopped => write!(f, "raft node stopped"),
            Self::Timeout => write!(f, "raft operation timed out"),
            Self::Corruption(msg) => write!(f, "raft WAL/snapshot corruption: {msg}"),
            Self::Snapshot(msg) => write!(f, "raft snapshot error: {msg}"),
            Self::Io(msg) => write!(f, "raft io error: {msg}"),
            Self::Wire(msg) => write!(f, "raft wire error: {msg}"),
            Self::StateMachineStopped(index) => {
                write!(f, "member state machine stopped at index {index}")
            }
            Self::StateMachine(msg) => write!(f, "raft state machine error: {msg}"),
        }
    }
}

impl std::error::Error for RaftError {}

/// Durable consensus metadata persisted before voting or starting an election.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HardState {
    pub term: LeaderTerm,
    pub voted_for: Option<NodeId>,
}

/// Compacted state-machine snapshot plus consensus metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub last_included_index: u64,
    pub last_included_term: LeaderTerm,
    pub config: ClusterConfig,
    /// Shared immutable snapshot payload (`Arc<[u8]>` avoids redundant multi-MiB copies
    /// between `RaftCore`, `RaftEffect::Persist`, and `RaftEffect::InstallLocalSnapshot`).
    pub data: Arc<[u8]>,
}

/// Durable persistence batch emitted by [`RaftCore`] to the WAL writer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistRequest {
    pub persist_id: u64,
    pub hard_state: Option<HardState>,
    /// If `Some(k)`, discard previously persisted log entries with `index > k`
    /// before appending `entries`.
    pub truncate_after: Option<u64>,
    pub entries: Vec<LogEntry>,
    /// If `Some`, atomically write this snapshot and rotate the WAL with `snapshot_suffix`.
    pub snapshot: Option<Snapshot>,
    pub snapshot_suffix: Vec<LogEntry>,
}

/// Durability confirmation sent back to [`RaftCore`] after the WAL writer syncs.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PersistAck {
    pub persist_id: u64,
}

/// Committed application log entry delivered to the state machine or returned by `replay_from`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommittedEntry {
    pub index: u64,
    pub term: LeaderTerm,
    pub payload: Vec<u8>,
}

/// Side effects emitted by [`RaftCore`] for the I/O runtime or DST harness to execute.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RaftEffect {
    /// Send a single RPC frame to `to`.
    SendRpc { to: NodeId, rpc: RaftRpc },
    /// Broadcast an identical RPC frame (e.g. pipelined `AppendEntries`) to multiple peers.
    BroadcastRpc { targets: Vec<NodeId>, rpc: RaftRpc },
    /// Persist hard-state / log truncation / log entries / snapshot to durable WAL.
    Persist(PersistRequest),
    /// Apply newly committed normal entries (and notify conf-change commits).
    ApplyCommitted {
        up_to_index: u64,
        entries: Vec<LogEntry>,
    },
    /// Restore the snapshot, then acknowledge it with the actor's stop-aware
    /// `RaftCore::on_snapshot_restored`, or [`RaftCore::on_applied`] for a healthy simulator.
    InstallLocalSnapshot(Snapshot),
    /// Resolve a pending linearizable `ReadIndex` request.
    CompleteReadIndex {
        req_id: u64,
        result: Result<u64, RaftError>,
    },
    /// Effective cluster configuration changed (transport should register new peers).
    ConfigChanged(ClusterConfig),
    /// Leader stepped down or lost leadership; fail any pending client proposals.
    LeadershipLost {
        leader_hint: Option<NodeId>,
        current_term: LeaderTerm,
    },
}

/// Configuration knobs for [`RaftCore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RaftCoreConfig {
    pub id: NodeId,
    pub heartbeat_interval_ms: u64,
    pub election_timeout_min_ms: u64,
    pub election_timeout_max_ms: u64,
    /// Enable Raft §9.6 PreVote to prevent partitioned nodes from inflating cluster terms.
    pub pre_vote: bool,
    /// Enable leader CheckQuorum so a partitioned leader steps down and rejects `ReadIndex`.
    pub check_quorum: bool,
    /// Quorum liveness window in milliseconds before CheckQuorum steps the leader down.
    pub check_quorum_timeout_ms: u64,
    /// Serve leader leases ([`RaftCore::lease_until_ms`]). Off by default: turn it on only once
    /// every voter runs a build with the start-up vote refusal and the same
    /// `election_timeout_min_ms` and `lease_margin_ms`.
    pub lease_reads: bool,
    /// The leader lease lasts `election_timeout_min_ms - lease_margin_ms` from the send time of
    /// the latest heartbeat a quorum answered; values below [`MIN_LEASE_MARGIN_MS`] count as it.
    pub lease_margin_ms: u64,
    /// Deterministic PRNG seed for election timeout jitter.
    pub rng_seed: u64,
    /// Maximum payload bytes per `InstallSnapshot` RPC chunk (default: 4 MiB).
    /// Clamped to `1..=MAX_SNAPSHOT_BYTES` at send time.
    pub snapshot_chunk_bytes: usize,
}

impl RaftCoreConfig {
    pub fn new(id: NodeId) -> Self {
        let seed = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
        Self {
            id,
            heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            election_timeout_min_ms: DEFAULT_ELECTION_TIMEOUT_MIN_MS,
            election_timeout_max_ms: DEFAULT_ELECTION_TIMEOUT_MAX_MS,
            pre_vote: true,
            check_quorum: true,
            check_quorum_timeout_ms: DEFAULT_ELECTION_TIMEOUT_MAX_MS * 2,
            lease_reads: false,
            lease_margin_ms: DEFAULT_LEASE_MARGIN_MS,
            rng_seed: if seed == 0 { 1 } else { seed },
            snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
        }
    }
}

/// Recovered persistent state used to initialize [`RaftCore`] after restart.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecoveredState {
    pub hard_state: HardState,
    pub snapshot: Option<Snapshot>,
    pub entries: Vec<LogEntry>,
}

#[derive(Clone, Debug)]
struct PeerProgress {
    next_index: u64,
    match_index: u64,
    stopped: bool,
    stopped_read_ctx: u64,
    /// `true` once this peer has answered an `AppendEntries` in the current term with
    /// `stopped == false` (and has not since reported `stopped == true`).
    healthy_in_term: bool,
    probe_mode: bool,
    inflight_rpcs: usize,
    snapshot_in_flight: bool,
    /// `last_included_index` of the snapshot currently being streamed to this peer (`0` if none).
    snapshot_target_index: u64,
    /// Next byte offset to send for `snapshot_target_index`.
    snapshot_offset: u64,
    last_send_ms: u64,
    last_ack_ms: u64,
    acked_read_ctx: u64,
    /// Send time of the newest `read_ctx` this peer answered in the current term.
    lease_ack_ms: Option<u64>,
}

/// Follower-side reassembly buffer for a multi-chunk `InstallSnapshot` transfer.
#[derive(Clone, Debug)]
struct PendingSnapshot {
    term: LeaderTerm,
    last_included_index: u64,
    last_included_term: LeaderTerm,
    config: ClusterConfig,
    data: Vec<u8>,
}

#[derive(Clone, Debug)]
struct InFlightPersist {
    persist_id: u64,
    /// `HardState` persisted by this request, if any.
    hard_state: Option<HardState>,
    /// Highest log index covered by this persist if no subsequent truncation invalidated it.
    max_log_index: u64,
    /// Snapshot `last_included_index` persisted by this request, if any.
    snapshot_index: Option<u64>,
    /// Whether this persist still corresponds to the current log prefix (not truncated away).
    log_valid: bool,
    /// Outbound RPCs gated on this persistence completing (only sent if `rpc_term == current_term`).
    deferred_rpcs: Vec<(LeaderTerm, NodeId, RaftRpc)>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct AutoTransfer {
    target: NodeId,
    deadline_ms: u64,
}

#[derive(Clone, Debug)]
struct PendingRead {
    req_id: u64,
    read_index: u64,
    ctx: u64,
    confirmed: bool,
}

/// Pure sans-I/O Raft consensus state machine.
pub struct RaftCore {
    cfg: RaftCoreConfig,
    role: Role,
    current_term: LeaderTerm,
    voted_for: Option<NodeId>,
    leader_id: Option<NodeId>,

    // Compactable log: `log[i].index == snapshot_index + 1 + i`.
    snapshot_index: u64,
    snapshot_term: LeaderTerm,
    snapshot_config: ClusterConfig,
    snapshot_data: Option<Arc<[u8]>>,
    pending_snapshot: Option<PendingSnapshot>,
    log: VecDeque<LogEntry>,

    // Durable persistence tracking (updated ONLY on `on_persisted`).
    next_persist_id: u64,
    persisted_hard_state: HardState,
    persisted_index: u64,
    persisted_snapshot_index: u64,
    in_flight_persists: VecDeque<InFlightPersist>,

    // Commit and apply watermarks.
    commit_index: u64,
    emitted_apply_index: u64,
    pub(super) stopped_at: Option<u64>,
    applied_index: u64,

    // Effective config (updated immediately on ConfChange append per Raft §6)
    // and index of the most recent ConfChange entry in the log (or snapshot_index).
    config: ClusterConfig,
    last_config_index: u64,

    // Election & timing state (explicit `now_ms`, zero wall clock).
    votes_granted: HashSet<NodeId>,
    election_deadline_ms: u64,
    last_leader_heard_ms: Option<u64>,
    last_heartbeat_sent_ms: u64,
    leader_elected_ms: u64,
    rng_state: u64,

    // Leader-only replication & ReadIndex state.
    peers: HashMap<NodeId, PeerProgress>,
    leader_noop_index: u64,
    read_ctx_seq: u64,
    /// `(read_ctx, first send time)` for the contexts recent enough to extend the lease.
    read_ctx_sent: VecDeque<(u64, u64)>,
    pending_reads: VecDeque<PendingRead>,
    /// Raft §3.10 active leadership transfer target (`Some` only while leader and transferring).
    /// While `Some`, new proposals are rejected and `lease_until_ms()` returns `None`.
    lead_transferee: Option<NodeId>,
    /// Active automatic leadership transfer initiated because `self.stopped_at.is_some()`.
    /// Distinct from an explicit caller transfer so auto-transfer timeout/fallback never
    /// clobbers an explicit `start_transfer_leadership` call.
    auto_transfer: Option<AutoTransfer>,
    /// Voters already tried by automatic leadership transfer in `current_term`.
    /// Bounded to at most one attempt per voter per term so two nodes can never ping-pong
    /// or storm `TimeoutNow`.
    auto_transfer_tried: HashSet<NodeId>,
    /// Set to `true` once this leader emits `TimeoutNow` in `current_term`; cleared only in
    /// `become_leader()`. Prevents an aborted transfer from re-enabling a term-`T` leader lease
    /// while a delayed `TimeoutNow` could still trigger a forced term-`T+1` election.
    lease_revoked_for_term: bool,
}

impl RaftCore {
    /// Construct a fresh or crash-recovered [`RaftCore`] at simulated/wall timestamp `now_ms`.
    pub fn new(
        cfg: RaftCoreConfig,
        initial_config: ClusterConfig,
        recovered: RecoveredState,
        now_ms: u64,
    ) -> Self {
        let mut seed = cfg.rng_seed;
        if seed == 0 {
            seed = 0x1234_5678_9ABC_DEF0;
        }

        let (snapshot_index, snapshot_term, snapshot_config, snapshot_data) =
            match recovered.snapshot {
                Some(snap) => (
                    snap.last_included_index,
                    snap.last_included_term,
                    snap.config,
                    Some(snap.data),
                ),
                None => (0, LeaderTerm(0), initial_config, None),
            };

        let mut log = VecDeque::with_capacity(recovered.entries.len().max(256));
        for entry in recovered.entries {
            if entry.index > snapshot_index {
                debug_assert_eq!(entry.index, snapshot_index + 1 + log.len() as u64);
                log.push_back(entry);
            }
        }

        let last_recovered_idx = snapshot_index + log.len() as u64;
        let mut recovered_hs = recovered.hard_state;
        if recovered_hs.term < snapshot_term {
            recovered_hs = HardState {
                term: snapshot_term,
                voted_for: None,
            };
        }

        let mut core = Self {
            cfg,
            role: Role::Follower,
            current_term: recovered_hs.term,
            voted_for: recovered_hs.voted_for,
            leader_id: None,
            snapshot_index,
            snapshot_term,
            snapshot_config: snapshot_config.clone(),
            snapshot_data,
            pending_snapshot: None,
            log,
            next_persist_id: 1,
            persisted_hard_state: recovered_hs,
            persisted_index: last_recovered_idx,
            persisted_snapshot_index: snapshot_index,
            in_flight_persists: VecDeque::new(),
            commit_index: snapshot_index,
            emitted_apply_index: snapshot_index,
            stopped_at: None,
            applied_index: snapshot_index,
            config: snapshot_config,
            last_config_index: snapshot_index,
            votes_granted: HashSet::new(),
            election_deadline_ms: now_ms,
            // A restarted voter may have answered a lease heartbeat just before it went down,
            // so it refuses votes for one election timeout as if it had just heard a leader.
            last_leader_heard_ms: Some(now_ms),
            last_heartbeat_sent_ms: now_ms,
            leader_elected_ms: now_ms,
            rng_state: seed,
            peers: HashMap::new(),
            leader_noop_index: 0,
            read_ctx_seq: 0,
            read_ctx_sent: VecDeque::new(),
            pending_reads: VecDeque::new(),
            lead_transferee: None,
            auto_transfer: None,
            auto_transfer_tried: HashSet::new(),
            lease_revoked_for_term: false,
        };
        core.rebuild_effective_config();
        core.reset_election_deadline(now_ms);
        core
    }

    // --- Inspection getters ---

    #[inline]
    pub fn id(&self) -> NodeId {
        self.cfg.id
    }

    #[inline]
    pub fn role(&self) -> Role {
        self.role
    }

    #[inline]
    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }

    #[inline]
    pub fn current_term(&self) -> LeaderTerm {
        self.current_term
    }

    #[inline]
    pub fn voted_for(&self) -> Option<NodeId> {
        self.voted_for
    }

    #[inline]
    pub fn leader_id(&self) -> Option<NodeId> {
        self.leader_id
    }

    /// Active leadership-transfer target, if this leader is currently transferring leadership.
    #[inline]
    pub fn lead_transferee(&self) -> Option<NodeId> {
        self.lead_transferee
    }

    /// Returns `true` while this leader is transferring leadership (proposals paused, lease ended).
    #[inline]
    pub fn is_transferring_leadership(&self) -> bool {
        self.role == Role::Leader && self.lead_transferee.is_some()
    }

    #[inline]
    pub fn commit_index(&self) -> u64 {
        self.commit_index
    }

    #[inline]
    pub fn applied_index(&self) -> u64 {
        self.applied_index
    }

    #[inline]
    pub fn persisted_index(&self) -> u64 {
        self.persisted_index
    }

    #[inline]
    pub fn snapshot_index(&self) -> u64 {
        self.snapshot_index
    }

    /// Highest snapshot `last_included_index` confirmed durable via [`Self::on_persisted`]
    /// (or recovered on startup).
    #[inline]
    pub fn persisted_snapshot_index(&self) -> u64 {
        self.persisted_snapshot_index
    }

    /// The first snapshot write still in flight that covers `index`, by persist id.
    pub fn in_flight_snapshot_persist(&self, index: u64) -> Option<u64> {
        self.in_flight_persists
            .iter()
            .find(|p| p.snapshot_index.is_some_and(|s| s >= index))
            .map(|p| p.persist_id)
    }

    #[inline]
    pub fn snapshot_term(&self) -> LeaderTerm {
        self.snapshot_term
    }

    #[inline]
    pub fn last_log_index(&self) -> u64 {
        self.snapshot_index + self.log.len() as u64
    }

    #[inline]
    pub fn last_log_term(&self) -> LeaderTerm {
        self.log.back().map_or(self.snapshot_term, |e| e.term)
    }

    #[inline]
    pub fn config(&self) -> &ClusterConfig {
        &self.config
    }

    #[inline]
    pub fn snapshot_config(&self) -> &ClusterConfig {
        &self.snapshot_config
    }

    /// Index of the most recent decodable configuration entry in the in-memory log,
    /// or `snapshot_index` when none is present.
    #[inline]
    pub fn last_config_index(&self) -> u64 {
        self.last_config_index
    }

    /// Return the configuration in effect at `self.commit_index`.
    pub fn committed_config(&self) -> ClusterConfig {
        if self.last_config_index <= self.snapshot_index {
            return self.snapshot_config.clone();
        }
        if self.last_config_index <= self.commit_index {
            return self.config.clone();
        }
        let count = self.commit_index.saturating_sub(self.snapshot_index) as usize;
        for entry in self.log.iter().take(count).rev() {
            if entry.kind == EntryKind::ConfChange
                && let Ok(decoded) = ClusterConfig::decode(&entry.payload)
            {
                return decoded;
            }
        }
        self.snapshot_config.clone()
    }

    #[inline]
    pub fn log_len(&self) -> usize {
        self.log.len()
    }

    pub fn entry_at(&self, index: u64) -> Option<&LogEntry> {
        if index <= self.snapshot_index {
            return None;
        }
        let off = (index - self.snapshot_index - 1) as usize;
        self.log.get(off)
    }

    pub fn term_at(&self, index: u64) -> Option<LeaderTerm> {
        if index == self.snapshot_index {
            return Some(self.snapshot_term);
        }
        if index < self.snapshot_index {
            return None;
        }
        let off = (index - self.snapshot_index - 1) as usize;
        self.log.get(off).map(|e| e.term)
    }

    pub fn peer_match_index(&self, peer_id: NodeId) -> Option<u64> {
        if peer_id == self.cfg.id {
            return Some(self.persisted_index);
        }
        self.peers.get(&peer_id).map(|p| p.match_index)
    }

    pub fn is_learner_caught_up(&self, learner_id: NodeId, target_index: u64) -> bool {
        self.peers
            .get(&learner_id)
            .is_some_and(|p| !p.stopped && p.match_index >= target_index)
    }

    /// Return committed [`EntryKind::Normal`] entries retained in memory with
    /// `index >= from_index` in ascending index order.
    pub fn replay_committed_from(&self, from_index: u64) -> Vec<CommittedEntry> {
        let start = from_index.max(self.snapshot_index + 1);
        if start > self.commit_index {
            return Vec::new();
        }
        let start_off = (start - self.snapshot_index - 1) as usize;
        let mut out = Vec::new();
        for entry in self.log.iter().skip(start_off) {
            if entry.index > self.commit_index {
                break;
            }
            if entry.kind == EntryKind::Normal {
                out.push(CommittedEntry {
                    index: entry.index,
                    term: entry.term,
                    payload: entry.payload.clone(),
                });
            }
        }
        out
    }

    /// Local reads on this leader are linearizable while `now_ms < lease_until_ms()`.
    ///
    /// Why it is safe: a voter that handles an `AppendEntries` refuses `PreVote` and (with
    /// CheckQuorum) `RequestVote` for `election_timeout_min_ms` after it, and a freshly
    /// started voter does the same, so nobody can win an election within that time of the
    /// send of any heartbeat a quorum answered. The lease is dated from the send time of the
    /// newest heartbeat a quorum answered, and lasts the election timeout minus
    /// `lease_margin_ms`, so it ends before another leader can exist. This leader counts
    /// itself because it can only vote after stepping down, which ends its lease.
    ///
    /// Requirements, none of which the code can check:
    /// - `lease_reads` is on only once every voter runs a build with the start-up refusal
    ///   (not during a rolling upgrade or rollback across it), with the same
    ///   `election_timeout_min_ms` and `lease_margin_ms`;
    /// - the margin covers [`MIN_LEASE_MARGIN_MS`] of rounding plus the clock-rate difference
    ///   between any two voters over one election timeout (the simulation tests ±10% rates);
    /// - the leader's monotonic clock keeps running in real time: no lease reads on a host
    ///   that can suspend, or a VM that can be paused or live-migrated, since
    ///   `CLOCK_MONOTONIC` stops there and the lease would outlive real time.
    ///
    /// Also requires CheckQuorum and the leader's no-op applied, so the local state holds
    /// every entry committed before this term.
    pub fn lease_until_ms(&self) -> Option<u64> {
        if !self.cfg.lease_reads
            || self.stopped_at.is_some()
            || self.role != Role::Leader
            || self.lead_transferee.is_some()
            || self.lease_revoked_for_term
            || !self.cfg.check_quorum
            || self.applied_index < self.leader_noop_index
        {
            return None;
        }
        let lease = self
            .cfg
            .election_timeout_min_ms
            .saturating_sub(self.cfg.lease_margin_ms.max(MIN_LEASE_MARGIN_MS))
            .min(self.cfg.check_quorum_timeout_ms);
        if lease == 0 {
            return None;
        }
        let mut acks: Vec<u64> = self
            .config
            .voters
            .iter()
            .filter_map(|&v| {
                if v == self.cfg.id {
                    Some(u64::MAX)
                } else {
                    self.peers.get(&v).and_then(|p| p.lease_ack_ms)
                }
            })
            .collect();
        let quorum = self.config.quorum_size();
        if quorum == 0 || acks.len() < quorum {
            return None;
        }
        acks.sort_unstable_by(|a, b| b.cmp(a));
        Some(acks[quorum - 1].saturating_add(lease))
    }

    /// Next timer deadline in `now_ms` units so event loops can sleep accurately.
    pub fn next_deadline_ms(&self) -> u64 {
        match self.role {
            Role::Leader => {
                let hb = self
                    .last_heartbeat_sent_ms
                    .saturating_add(self.cfg.heartbeat_interval_ms);
                match self.auto_transfer {
                    Some(at) => hb.min(at.deadline_ms),
                    None => hb,
                }
            }
            Role::Follower | Role::PreCandidate | Role::Candidate => self.election_deadline_ms,
        }
    }

    // --- Event handlers ---

    /// Advance timers at `now_ms`.
    pub fn tick(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        match self.role {
            Role::Leader => {
                if self.cfg.check_quorum
                    && now_ms.saturating_sub(self.leader_elected_ms)
                        >= self.cfg.check_quorum_timeout_ms
                    && !self.has_recent_quorum(now_ms)
                {
                    self.become_follower(self.current_term, None, now_ms, effects);
                    return;
                }
                if let Some(at) = self.auto_transfer
                    && (!self.config.is_voter(at.target)
                        || self.peer_stopped(at.target)
                        || now_ms >= at.deadline_ms)
                {
                    self.auto_transfer = None;
                    if self.lead_transferee == Some(at.target) {
                        self.lead_transferee = None;
                    }
                    self.maybe_auto_transfer_leadership(now_ms, effects);
                } else if self.stopped_at.is_some() && self.lead_transferee.is_none() {
                    self.maybe_auto_transfer_leadership(now_ms, effects);
                }
                if now_ms.saturating_sub(self.last_heartbeat_sent_ms)
                    >= self.cfg.heartbeat_interval_ms
                {
                    self.send_heartbeats_or_retries(now_ms, effects);
                    if let Some(target) = self.lead_transferee {
                        if !self.config.is_voter(target) {
                            self.lead_transferee = None;
                            if self.auto_transfer.is_some_and(|at| at.target == target) {
                                self.auto_transfer = None;
                            }
                        } else {
                            self.maybe_send_timeout_now(target, effects);
                        }
                    }
                    self.last_heartbeat_sent_ms = now_ms;
                }
            }
            Role::Follower | Role::PreCandidate | Role::Candidate => {
                if self.config.is_voter(self.cfg.id) && now_ms >= self.election_deadline_ms {
                    if self.cfg.pre_vote && self.role != Role::PreCandidate {
                        self.start_pre_vote(now_ms, effects);
                    } else if self.cfg.pre_vote && self.role == Role::PreCandidate {
                        // Retry PreVote on timeout without inflating term.
                        self.start_pre_vote(now_ms, effects);
                    } else {
                        self.start_election(now_ms, effects);
                    }
                }
            }
        }
    }

    /// Notify [`RaftCore`] that the WAL writer finished syncing up through `ack.persist_id`.
    pub fn on_persisted(&mut self, ack: PersistAck, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        let mut released_rpcs: Vec<(LeaderTerm, NodeId, RaftRpc)> = Vec::new();
        while let Some(front) = self.in_flight_persists.front() {
            if front.persist_id > ack.persist_id {
                break;
            }
            let item = self.in_flight_persists.pop_front().unwrap();
            if let Some(hs) = item.hard_state {
                self.persisted_hard_state = hs;
            }
            if let Some(snap_idx) = item.snapshot_index
                && snap_idx > self.persisted_snapshot_index
            {
                self.persisted_snapshot_index = snap_idx;
            }
            if item.log_valid && item.max_log_index > self.persisted_index {
                self.persisted_index = item.max_log_index.min(self.last_log_index());
            }
            released_rpcs.extend(item.deferred_rpcs);
        }

        for (rpc_term, to, rpc) in released_rpcs {
            // Drop stale-term deferred RPCs if we stepped down or advanced term while WAL ran.
            if rpc_term == self.current_term {
                effects.push(RaftEffect::SendRpc { to, rpc });
            }
        }

        // Single-voter candidate wins election once its HardState is durable.
        if self.role == Role::Candidate
            && self.is_hard_state_durable()
            && self.votes_granted.len() >= self.config.quorum_size()
        {
            self.become_leader(now_ms, effects);
            return;
        }

        if self.role == Role::Leader {
            self.advance_commit(now_ms, effects);
        }
    }

    /// Notify [`RaftCore`] that the state machine has applied entries through `applied_index`.
    pub fn on_applied(&mut self, applied_index: u64, effects: &mut Vec<RaftEffect>) {
        self.applied_index = self.applied_index.max(applied_index.min(self.commit_index));
        if let Some(index) = self.stopped_at {
            self.applied_index = self.applied_index.min(index - 1);
        }
        self.maybe_complete_reads(effects);
    }

    /// Record that the local state machine stopped at `index` and, if this node is leader,
    /// initiate automatic leadership transfer to a proven-healthy voter when one is available.
    pub fn on_state_machine_stopped(
        &mut self,
        index: u64,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        self.stopped_at = Some(index);
        self.applied_index = self.applied_index.min(index.saturating_sub(1));
        self.maybe_complete_reads(effects);
        self.maybe_auto_transfer_leadership(now_ms, effects);
    }

    /// Process an inbound peer-to-peer [`RaftRpc`] at `now_ms`.
    pub fn handle_rpc(&mut self, rpc: RaftRpc, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        match rpc {
            RaftRpc::PreVote {
                next_term,
                candidate_id,
                last_log_index,
                last_log_term,
            } => self.on_pre_vote(
                next_term,
                candidate_id,
                last_log_index,
                last_log_term,
                now_ms,
                effects,
            ),
            RaftRpc::PreVoteResp {
                term,
                from,
                vote_granted,
            } => self.on_pre_vote_resp(term, from, vote_granted, now_ms, effects),
            RaftRpc::RequestVote {
                term,
                candidate_id,
                last_log_index,
                last_log_term,
                force,
            } => self.on_request_vote(
                term,
                candidate_id,
                last_log_index,
                last_log_term,
                force,
                now_ms,
                effects,
            ),
            RaftRpc::RequestVoteResp {
                term,
                from,
                vote_granted,
            } => self.on_request_vote_resp(term, from, vote_granted, now_ms, effects),
            RaftRpc::TimeoutNow { term, from } => self.on_timeout_now(term, from, now_ms, effects),
            RaftRpc::AppendEntries {
                term,
                leader_id,
                prev_log_index,
                prev_log_term,
                leader_commit,
                read_ctx,
                entries,
            } => self.on_append_entries(
                term,
                leader_id,
                prev_log_index,
                prev_log_term,
                leader_commit,
                read_ctx,
                entries,
                now_ms,
                effects,
            ),
            RaftRpc::AppendEntriesResp {
                term,
                from,
                success,
                match_index,
                conflict_term,
                conflict_index,
                read_ctx,
                stopped,
            } => self.on_append_entries_resp(
                term,
                from,
                success,
                match_index,
                conflict_term,
                conflict_index,
                read_ctx,
                stopped,
                now_ms,
                effects,
            ),
            RaftRpc::InstallSnapshot {
                term,
                leader_id,
                last_included_index,
                last_included_term,
                config,
                offset,
                done,
                data,
            } => self.on_install_snapshot(
                term,
                leader_id,
                last_included_index,
                last_included_term,
                config,
                offset,
                done,
                data,
                now_ms,
                effects,
            ),
            RaftRpc::InstallSnapshotResp {
                term,
                from,
                success,
                match_index,
                next_offset,
            } => self.on_install_snapshot_resp(
                term,
                from,
                success,
                match_index,
                next_offset,
                now_ms,
                effects,
            ),
        }
    }

    #[inline]
    fn current_hard_state(&self) -> HardState {
        HardState {
            term: self.current_term,
            voted_for: self.voted_for,
        }
    }

    #[inline]
    fn is_hard_state_durable(&self) -> bool {
        self.persisted_hard_state == self.current_hard_state()
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_persist(
        &mut self,
        hard_state: Option<HardState>,
        truncate_after: Option<u64>,
        entries: Vec<LogEntry>,
        snapshot: Option<Snapshot>,
        snapshot_suffix: Vec<LogEntry>,
        max_log_index: u64,
        deferred_rpcs: Vec<(LeaderTerm, NodeId, RaftRpc)>,
        effects: &mut Vec<RaftEffect>,
    ) {
        let persist_id = self.next_persist_id;
        self.next_persist_id += 1;

        let snapshot_index = snapshot.as_ref().map(|s| s.last_included_index);
        self.in_flight_persists.push_back(InFlightPersist {
            persist_id,
            hard_state,
            max_log_index,
            snapshot_index,
            log_valid: true,
            deferred_rpcs,
        });

        effects.push(RaftEffect::Persist(PersistRequest {
            persist_id,
            hard_state,
            truncate_after,
            entries,
            snapshot,
            snapshot_suffix,
        }));
    }

    fn attach_deferred_rpc(
        &mut self,
        term: LeaderTerm,
        to: NodeId,
        rpc: RaftRpc,
        effects: &mut Vec<RaftEffect>,
    ) {
        if let Some(back) = self.in_flight_persists.back_mut() {
            back.deferred_rpcs.push((term, to, rpc));
        } else {
            effects.push(RaftEffect::SendRpc { to, rpc });
        }
    }

    fn send_or_persist_follower_resp(
        &mut self,
        hard_state_changed: bool,
        leader_id: NodeId,
        resp: RaftRpc,
        effects: &mut Vec<RaftEffect>,
    ) {
        if hard_state_changed {
            let cur_term = self.current_term;
            let persisted = self.persisted_index;
            self.enqueue_persist(
                Some(self.current_hard_state()),
                None,
                Vec::new(),
                None,
                Vec::new(),
                persisted,
                vec![(cur_term, leader_id, resp)],
                effects,
            );
        } else if !self.is_hard_state_durable() {
            self.attach_deferred_rpc(self.current_term, leader_id, resp, effects);
        } else {
            effects.push(RaftEffect::SendRpc {
                to: leader_id,
                rpc: resp,
            });
        }
    }

    fn invalidate_in_flight_above(&mut self, keep_up_to: u64) {
        for item in &mut self.in_flight_persists {
            if item.max_log_index > keep_up_to {
                item.max_log_index = keep_up_to;
            }
            item.deferred_rpcs.clear();
        }
    }

    fn invalidate_all_in_flight_logs(&mut self) {
        for item in &mut self.in_flight_persists {
            item.log_valid = false;
            item.deferred_rpcs.clear();
        }
    }

    // --- Miscellaneous helpers ---

    #[inline]
    fn effective_snapshot_chunk_bytes(&self) -> usize {
        self.cfg.snapshot_chunk_bytes.clamp(1, MAX_SNAPSHOT_BYTES)
    }

    fn is_log_up_to_date(&self, last_log_index: u64, last_log_term: LeaderTerm) -> bool {
        let my_term = self.last_log_term();
        last_log_term > my_term
            || (last_log_term == my_term && last_log_index >= self.last_log_index())
    }

    fn is_leader_lease_active(&self, now_ms: u64) -> bool {
        if self.role == Role::Leader {
            return self.has_recent_quorum(now_ms);
        }
        self.last_leader_heard_ms
            .is_some_and(|heard| now_ms.saturating_sub(heard) < self.cfg.election_timeout_min_ms)
    }

    fn has_recent_quorum(&self, now_ms: u64) -> bool {
        let quorum = self.config.quorum_size();
        let mut active = 0usize;
        for &vid in &self.config.voters {
            if vid == self.cfg.id
                || self.peers.get(&vid).is_some_and(|p| {
                    now_ms.saturating_sub(p.last_ack_ms) <= self.cfg.check_quorum_timeout_ms
                })
            {
                active += 1;
            }
        }
        active >= quorum
    }

    fn last_index_of_term(&self, term: LeaderTerm) -> Option<u64> {
        for entry in self.log.iter().rev() {
            if entry.term == term {
                return Some(entry.index);
            }
            if entry.term < term {
                break;
            }
        }
        if self.snapshot_index > 0 && self.snapshot_term == term {
            return Some(self.snapshot_index);
        }
        None
    }

    fn next_rand_u64(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng_state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn reset_election_deadline(&mut self, now_ms: u64) {
        let min = self.cfg.election_timeout_min_ms.max(1);
        let max = self.cfg.election_timeout_max_ms.max(min);
        let span = max - min;
        let offset = if span == 0 {
            0
        } else {
            self.next_rand_u64() % (span + 1)
        };
        self.election_deadline_ms = now_ms.saturating_add(min + offset);
    }
}

mod election;
mod membership;
mod replication;
mod snapshot;

#[cfg(test)]
mod tests;
