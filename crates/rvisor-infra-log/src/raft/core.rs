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
    ClusterConfig, ConfChange, DEFAULT_SNAPSHOT_CHUNK_BYTES, EntryKind, LogEntry,
    MAX_APPEND_ENTRIES_BYTES, MAX_PROPOSAL_BYTES, MAX_SNAPSHOT_BYTES, MAX_TOTAL_SNAPSHOT_BYTES,
    NodeId, RaftRpc,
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

    /// Propose a batch of application payloads on the leader.
    ///
    /// Returns the assigned `(index, term)` pairs in order, or [`RaftError`].
    pub fn propose_batch(
        &mut self,
        payloads: Vec<Vec<u8>>,
        expected_term: Option<LeaderTerm>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) -> Result<Vec<(u64, LeaderTerm)>, RaftError> {
        if self.role != Role::Leader {
            return Err(RaftError::NotLeader {
                leader_hint: self.leader_id,
                current_term: self.current_term,
            });
        }
        if self.lead_transferee.is_some() {
            return Err(RaftError::NotLeader {
                leader_hint: self.lead_transferee,
                current_term: self.current_term,
            });
        }
        if let Some(index) = self.stopped_at {
            return Err(RaftError::StateMachineStopped(index));
        }
        if let Some(exp) = expected_term
            && exp != self.current_term
        {
            return Err(RaftError::StaleLeaderTerm {
                expected: exp,
                actual: self.current_term,
            });
        }
        if payloads.is_empty() {
            return Ok(Vec::new());
        }
        for payload in &payloads {
            if payload.len() > MAX_PROPOSAL_BYTES {
                return Err(RaftError::Wire(format!(
                    "proposal payload {} bytes exceeds MAX_PROPOSAL_BYTES ({MAX_PROPOSAL_BYTES})",
                    payload.len()
                )));
            }
        }

        let first_new_index = self.last_log_index() + 1;
        let term = self.current_term;
        let mut assigned = Vec::with_capacity(payloads.len());
        let mut persist_entries = Vec::with_capacity(payloads.len());

        for payload in payloads {
            let idx = self.last_log_index() + 1;
            let entry = LogEntry {
                index: idx,
                term,
                kind: EntryKind::Normal,
                payload,
            };
            persist_entries.push(entry.clone());
            self.log.push_back(entry);
            assigned.push((idx, term));
        }

        // Overlap follower TCP replication with leader's own async WAL persistence.
        // Do NOT reset `last_heartbeat_sent_ms` here: `tick()` must still run
        // `send_heartbeats_or_retries()` every `heartbeat_interval_ms` under
        // continuous writes so probe-mode peers, snapshot timeouts, pipeline
        // rewinds, and leader lease `read_ctx` renewals are never starved.
        self.broadcast_new_entries(first_new_index, now_ms, effects);

        let last_new_index = self.last_log_index();
        self.enqueue_persist(
            None,
            None,
            persist_entries,
            None,
            Vec::new(),
            last_new_index,
            Vec::new(),
            effects,
        );

        Ok(assigned)
    }

    /// Propose a serialized single-server Raft §6 [`ConfChange`] on the leader.
    pub fn propose_conf_change(
        &mut self,
        change: ConfChange,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) -> Result<(u64, LeaderTerm), RaftError> {
        if self.role != Role::Leader {
            return Err(RaftError::NotLeader {
                leader_hint: self.leader_id,
                current_term: self.current_term,
            });
        }
        if self.lead_transferee.is_some() {
            return Err(RaftError::NotLeader {
                leader_hint: self.lead_transferee,
                current_term: self.current_term,
            });
        }
        if let Some(index) = self.stopped_at {
            return Err(RaftError::StateMachineStopped(index));
        }
        // Raft §6: a leader must have committed an entry in its current term
        // (its election Noop barrier) before proposing any single-server
        // membership change, and at most one uncommitted ConfChange may be in
        // flight at a time.
        if self.commit_index < self.leader_noop_index || self.last_config_index > self.commit_index
        {
            return Err(RaftError::ConfChangeInProgress);
        }

        if let ConfChange::PromoteLearner { node_id } = change
            && self.peer_stopped(node_id)
        {
            return Err(RaftError::InvalidConfig(format!(
                "learner {node_id} state machine has stopped"
            )));
        }
        let next_cfg = self
            .config
            .apply_change(&change)
            .map_err(RaftError::InvalidConfig)?;
        let cfg_bytes = next_cfg.encode();
        if cfg_bytes.len() > MAX_PROPOSAL_BYTES {
            return Err(RaftError::Wire(format!(
                "encoded ConfChange {} bytes exceeds MAX_PROPOSAL_BYTES ({MAX_PROPOSAL_BYTES})",
                cfg_bytes.len()
            )));
        }
        let idx = self.last_log_index() + 1;
        let term = self.current_term;
        let entry = LogEntry {
            index: idx,
            term,
            kind: EntryKind::ConfChange,
            payload: cfg_bytes,
        };
        self.log.push_back(entry.clone());
        self.apply_config_immediately(idx, next_cfg, now_ms, effects);

        self.broadcast_new_entries(idx, now_ms, effects);

        self.enqueue_persist(
            None,
            None,
            vec![entry],
            None,
            Vec::new(),
            idx,
            Vec::new(),
            effects,
        );

        Ok((idx, term))
    }

    /// Begin a linearizable Raft §6.4 `ReadIndex` round tagged with `req_id`.
    pub fn read_index(&mut self, req_id: u64, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        if let Some(index) = self.stopped_at {
            effects.push(RaftEffect::CompleteReadIndex {
                req_id,
                result: Err(RaftError::StateMachineStopped(index)),
            });
            return;
        }
        if self.role != Role::Leader {
            effects.push(RaftEffect::CompleteReadIndex {
                req_id,
                result: Err(RaftError::NotLeader {
                    leader_hint: self.leader_id,
                    current_term: self.current_term,
                }),
            });
            return;
        }

        let read_idx = self.commit_index.max(self.leader_noop_index);
        let ctx = self.next_read_ctx(now_ms);

        let single_voter = self.config.is_voter(self.cfg.id) && self.config.quorum_size() == 1;
        self.pending_reads.push_back(PendingRead {
            req_id,
            read_index: read_idx,
            ctx,
            confirmed: single_voter,
        });

        if single_voter {
            self.maybe_complete_reads(effects);
            return;
        }

        // Send an immediate lightweight heartbeat carrying `read_ctx` to every other voter.
        let voters: Vec<NodeId> = self
            .config
            .voters
            .iter()
            .copied()
            .filter(|&vid| vid != self.cfg.id)
            .collect();
        for vid in voters {
            self.send_read_heartbeat(vid, ctx, now_ms, effects);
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

    pub(super) fn on_snapshot_restored(
        &mut self,
        index: u64,
        stopped_at: Option<u64>,
        effects: &mut Vec<RaftEffect>,
    ) -> Result<(), RaftError> {
        if stopped_at == Some(0) {
            return Err(RaftError::StateMachine(
                "stopped_at reported zero at snapshot restore".into(),
            ));
        }
        self.stopped_at = stopped_at;
        if stopped_at.is_none() {
            if let Some(at) = self.auto_transfer.take()
                && self.lead_transferee == Some(at.target)
            {
                self.lead_transferee = None;
            }
            self.auto_transfer_tried.clear();
        }
        self.on_applied(index, effects);
        self.emit_committed_applies(effects);
        Ok(())
    }

    /// Compute the exact `(term, committed_config)` at `index` if `index` is currently
    /// covered by the in-memory log or equals `snapshot_index`.
    ///
    /// Used by off-loop snapshot compaction to capture consistent snapshot metadata on the
    /// Raft actor thread at the exact instant `StateMachine::begin_async_snapshot()` runs.
    pub fn snapshot_meta_at(&self, index: u64) -> Option<(LeaderTerm, ClusterConfig)> {
        let term = self.term_at(index)?;
        let mut cfg = self.snapshot_config.clone();
        if index > self.snapshot_index {
            let count = (index - self.snapshot_index) as usize;
            for entry in self.log.iter().take(count) {
                if entry.kind == EntryKind::ConfChange
                    && let Ok(decoded) = ClusterConfig::decode(&entry.payload)
                {
                    cfg = decoded;
                }
            }
        }
        Some((term, cfg))
    }

    /// Compact the log prefix up through `compact_index`, persisting `snapshot_data`
    /// atomically and retaining any log suffix `> compact_index`.
    ///
    /// Returns `Ok(false)` if `compact_index <= self.snapshot_index`, and returns
    /// `Err(RaftError::Snapshot(_))` if `compact_index > self.applied_index`,
    /// `compact_index > self.persisted_index`, or `snapshot_data.len() > MAX_TOTAL_SNAPSHOT_BYTES`.
    pub fn compact(
        &mut self,
        compact_index: u64,
        snapshot_data: impl Into<Arc<[u8]>>,
        effects: &mut Vec<RaftEffect>,
    ) -> Result<bool, RaftError> {
        let snapshot_data: Arc<[u8]> = snapshot_data.into();
        if snapshot_data.len() > MAX_TOTAL_SNAPSHOT_BYTES {
            return Err(RaftError::Snapshot(format!(
                "snapshot payload {} bytes exceeds MAX_TOTAL_SNAPSHOT_BYTES ({MAX_TOTAL_SNAPSHOT_BYTES})",
                snapshot_data.len()
            )));
        }
        if compact_index <= self.snapshot_index {
            return Ok(false);
        }
        if compact_index > self.applied_index || compact_index > self.persisted_index {
            return Err(RaftError::Snapshot(format!(
                "cannot compact to index {compact_index}: applied_index={}, persisted_index={}",
                self.applied_index, self.persisted_index
            )));
        }
        let target = compact_index;
        let Some((new_snap_term, new_snap_cfg)) = self.snapshot_meta_at(target) else {
            return Err(RaftError::Snapshot(format!(
                "cannot compact to index {target}: term unavailable (snapshot_index={})",
                self.snapshot_index
            )));
        };

        let drop_count = (target - self.snapshot_index) as usize;
        for _ in 0..drop_count {
            self.log.pop_front();
        }

        self.snapshot_index = target;
        self.snapshot_term = new_snap_term;
        self.snapshot_config = new_snap_cfg.clone();
        self.snapshot_data = Some(Arc::clone(&snapshot_data));
        if self
            .pending_snapshot
            .as_ref()
            .is_some_and(|p| p.last_included_index <= target)
        {
            self.pending_snapshot = None;
        }
        if self.last_config_index < target {
            self.last_config_index = target;
        }

        let snap = Snapshot {
            last_included_index: target,
            last_included_term: new_snap_term,
            config: new_snap_cfg,
            data: snapshot_data,
        };
        let suffix: Vec<LogEntry> = self.log.iter().cloned().collect();
        let last_idx = self.last_log_index();

        self.enqueue_persist(
            Some(HardState {
                term: self.current_term,
                voted_for: self.voted_for,
            }),
            None,
            Vec::new(),
            Some(snap),
            suffix,
            last_idx,
            Vec::new(),
            effects,
        );
        Ok(true)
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

    /// Begin a Raft §3.10 leadership transfer to `target` (or the most caught-up voter when
    /// `None`). Stops accepting new proposals, ends the local leader lease immediately, catches
    /// the target up if lagging, and sends `TimeoutNow` once `match_index >= last_log_index()`.
    pub fn start_transfer_leadership(
        &mut self,
        target: Option<NodeId>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) -> Result<NodeId, RaftError> {
        if self.role != Role::Leader {
            return Err(RaftError::NotLeader {
                leader_hint: self.leader_id,
                current_term: self.current_term,
            });
        }
        let chosen = match target {
            Some(id) => {
                if id == self.cfg.id {
                    return Err(RaftError::InvalidConfig(
                        "cannot transfer leadership to self".to_owned(),
                    ));
                }
                if !self.config.is_voter(id) {
                    return Err(RaftError::InvalidConfig(format!(
                        "leadership transfer target {id} is not a voter"
                    )));
                }
                if self.peer_stopped(id) {
                    return Err(RaftError::InvalidConfig(format!(
                        "transfer target {id} state machine has stopped"
                    )));
                }
                id
            }
            None => {
                let mut best: Option<(u64, NodeId)> = None;
                for &v in &self.config.voters {
                    if v == self.cfg.id || self.peer_stopped(v) {
                        continue;
                    }
                    let matched = self.peers.get(&v).map_or(0, |p| p.match_index);
                    match best {
                        None => best = Some((matched, v)),
                        Some((best_m, best_id))
                            if matched > best_m || (matched == best_m && v < best_id) =>
                        {
                            best = Some((matched, v));
                        }
                        _ => {}
                    }
                }
                best.map(|(_, id)| id).ok_or_else(|| {
                    RaftError::InvalidConfig("no other voter to transfer leadership to".to_owned())
                })?
            }
        };

        self.auto_transfer = None;
        self.lead_transferee = Some(chosen);
        if !self.maybe_send_timeout_now(chosen, effects) {
            self.send_to_peer(chosen, false, now_ms, effects);
        }
        Ok(chosen)
    }

    /// Abort an in-flight leadership transfer (e.g. on timeout) so this leader resumes accepting
    /// proposals if it is still leader. If `TimeoutNow` was already emitted in this term,
    /// `lease_revoked_for_term` stays `true` so a delayed `TimeoutNow` cannot violate Lease Safety
    /// (reads fall back to `ReadIndex` for the remainder of the term).
    pub fn abort_transfer_leadership(&mut self) {
        self.lead_transferee = None;
        self.auto_transfer = None;
    }

    /// Automatically initiate Raft §3.10 leadership transfer when this leader's own state machine
    /// has stopped (`self.stopped_at.is_some()`).
    ///
    /// Only selects a voter that has proven healthy in `current_term` (answered an `AppendEntries`
    /// with `stopped == false` and has not since reported `stopped == true`) and has not already
    /// been tried in `current_term`. This guarantees:
    /// - a newly elected stopped leader never transfers blindly to another stopped voter;
    /// - two stopped voters can never ping-pong leadership;
    /// - an unreachable or newly-stopped transfer target does not cause infinite `TimeoutNow` loops.
    fn maybe_auto_transfer_leadership(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        if self.role != Role::Leader || self.stopped_at.is_none() || self.lead_transferee.is_some()
        {
            return;
        }
        let mut best: Option<(u64, NodeId)> = None;
        for &v in &self.config.voters {
            if v == self.cfg.id || self.auto_transfer_tried.contains(&v) {
                continue;
            }
            let Some(p) = self.peers.get(&v) else {
                continue;
            };
            if !p.healthy_in_term || p.stopped {
                continue;
            }
            let matched = p.match_index;
            match best {
                None => best = Some((matched, v)),
                Some((best_m, best_id))
                    if matched > best_m || (matched == best_m && v < best_id) =>
                {
                    best = Some((matched, v));
                }
                _ => {}
            }
        }
        let Some((_, chosen)) = best else {
            return;
        };
        self.auto_transfer_tried.insert(chosen);
        self.lead_transferee = Some(chosen);
        let timeout_ms = self
            .cfg
            .election_timeout_max_ms
            .max(self.cfg.heartbeat_interval_ms * 2);
        self.auto_transfer = Some(AutoTransfer {
            target: chosen,
            deadline_ms: now_ms.saturating_add(timeout_ms),
        });
        if !self.maybe_send_timeout_now(chosen, effects)
            && self
                .peers
                .get(&chosen)
                .is_some_and(|p| p.inflight_rpcs == 0 && !p.snapshot_in_flight)
        {
            self.send_to_peer(chosen, false, now_ms, effects);
        }
    }

    pub(super) fn peer_stopped(&self, target: NodeId) -> bool {
        self.peers.get(&target).is_some_and(|p| p.stopped)
    }

    fn maybe_send_timeout_now(&mut self, target: NodeId, effects: &mut Vec<RaftEffect>) -> bool {
        if self
            .peers
            .get(&target)
            .is_some_and(|p| !p.stopped && p.match_index >= self.last_log_index())
        {
            self.lease_revoked_for_term = true;
            effects.push(RaftEffect::SendRpc {
                to: target,
                rpc: RaftRpc::TimeoutNow {
                    term: self.current_term,
                    from: self.cfg.id,
                },
            });
            true
        } else {
            false
        }
    }

    // --- Internal RPC handlers ---

    fn on_pre_vote(
        &mut self,
        next_term: LeaderTerm,
        candidate_id: NodeId,
        last_log_index: u64,
        last_log_term: LeaderTerm,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        // PreVote NEVER mutates `current_term`, `voted_for`, or role.
        // Note (Raft §4.2.2): do NOT require `self.config.is_voter(self.cfg.id)` to
        // respond to votes; a newly promoted voter may not yet have received its
        // own promotion entry, while candidates already filter votes by `voters`.
        let leader_active = self.is_leader_lease_active(now_ms);
        let up_to_date = self.is_log_up_to_date(last_log_index, last_log_term);
        let granted = !leader_active && next_term > self.current_term && up_to_date;

        let resp_term = if granted {
            next_term
        } else {
            self.current_term
        };
        effects.push(RaftEffect::SendRpc {
            to: candidate_id,
            rpc: RaftRpc::PreVoteResp {
                term: resp_term,
                from: self.cfg.id,
                vote_granted: granted,
            },
        });
    }

    fn on_pre_vote_resp(
        &mut self,
        term: LeaderTerm,
        from: NodeId,
        vote_granted: bool,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if !vote_granted && term > self.current_term {
            // Learn the cluster's existing higher term without inflating it.
            self.become_follower(term, None, now_ms, effects);
            return;
        }
        let expected_next = LeaderTerm(self.current_term.0 + 1);
        if self.role == Role::PreCandidate
            && vote_granted
            && term == expected_next
            && self.config.is_voter(from)
        {
            self.votes_granted.insert(from);
            if self.votes_granted.len() >= self.config.quorum_size() {
                self.start_election(now_ms, effects);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_request_vote(
        &mut self,
        term: LeaderTerm,
        candidate_id: NodeId,
        last_log_index: u64,
        last_log_term: LeaderTerm,
        force: bool,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        // Raft §4.2.3: when CheckQuorum is enabled, ignore disruptive RequestVotes
        // arriving while we have heard from a valid leader within `election_timeout_min_ms`
        // so removed or reconnecting servers cannot disrupt a healthy cluster.
        // Raft §3.10: a forced RequestVote triggered by `TimeoutNow` bypasses this guard
        // (the old leader ended its lease before sending `TimeoutNow`).
        if !force && self.cfg.check_quorum && self.is_leader_lease_active(now_ms) {
            let resp = RaftRpc::RequestVoteResp {
                term: self.current_term,
                from: self.cfg.id,
                vote_granted: false,
            };
            if !self.is_hard_state_durable() {
                self.attach_deferred_rpc(self.current_term, candidate_id, resp, effects);
            } else {
                effects.push(RaftEffect::SendRpc {
                    to: candidate_id,
                    rpc: resp,
                });
            }
            return;
        }

        let mut hard_state_changed = false;
        if term > self.current_term {
            self.step_down_for_higher_term(term, None, now_ms, effects);
            hard_state_changed = true;
        }

        // Note (Raft §4.2.2): respond to RequestVote even if our local config does
        // not yet list us as a voter (e.g. freshly promoted learner before catching up).
        let up_to_date = self.is_log_up_to_date(last_log_index, last_log_term);
        let can_vote = term == self.current_term
            && (self.voted_for.is_none() || self.voted_for == Some(candidate_id))
            && up_to_date;

        if can_vote {
            if self.voted_for != Some(candidate_id) {
                self.voted_for = Some(candidate_id);
                hard_state_changed = true;
            }
            self.reset_election_deadline(now_ms);
        }

        let resp = RaftRpc::RequestVoteResp {
            term: self.current_term,
            from: self.cfg.id,
            vote_granted: can_vote,
        };

        if hard_state_changed {
            // Must persist HardState before sending vote response!
            let cur_term = self.current_term;
            let persisted = self.persisted_index;
            self.enqueue_persist(
                Some(self.current_hard_state()),
                None,
                Vec::new(),
                None,
                Vec::new(),
                persisted,
                vec![(cur_term, candidate_id, resp)],
                effects,
            );
        } else if !self.is_hard_state_durable() {
            // An earlier persist for `current_term` or `voted_for` is still in flight;
            // defer BOTH granted and denied RequestVoteResp until HardState is durable.
            self.attach_deferred_rpc(self.current_term, candidate_id, resp, effects);
        } else {
            effects.push(RaftEffect::SendRpc {
                to: candidate_id,
                rpc: resp,
            });
        }
    }

    fn on_request_vote_resp(
        &mut self,
        term: LeaderTerm,
        from: NodeId,
        vote_granted: bool,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if term > self.current_term {
            self.become_follower(term, None, now_ms, effects);
            return;
        }
        if self.role == Role::Candidate
            && term == self.current_term
            && vote_granted
            && self.config.is_voter(from)
        {
            self.votes_granted.insert(from);
            if self.votes_granted.len() >= self.config.quorum_size() && self.is_hard_state_durable()
            {
                self.become_leader(now_ms, effects);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_append_entries(
        &mut self,
        term: LeaderTerm,
        leader_id: NodeId,
        prev_log_index: u64,
        prev_log_term: LeaderTerm,
        leader_commit: u64,
        read_ctx: u64,
        entries: Vec<LogEntry>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if term < self.current_term {
            let resp = RaftRpc::AppendEntriesResp {
                term: self.current_term,
                from: self.cfg.id,
                success: false,
                match_index: 0,
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                stopped: self.stopped_at.is_some(),
                read_ctx: 0, // A later leadership can reuse the old request's context.
            };
            if !self.is_hard_state_durable() {
                self.attach_deferred_rpc(self.current_term, leader_id, resp, effects);
            } else {
                effects.push(RaftEffect::SendRpc {
                    to: leader_id,
                    rpc: resp,
                });
            }
            return;
        }

        let mut hard_state_changed = false;
        if term > self.current_term {
            self.step_down_for_higher_term(term, Some(leader_id), now_ms, effects);
            hard_state_changed = true;
        } else if self.role != Role::Follower || self.leader_id != Some(leader_id) {
            let was_leader = self.role == Role::Leader;
            self.role = Role::Follower;
            self.leader_id = Some(leader_id);
            self.lead_transferee = None;
            self.auto_transfer = None;
            self.auto_transfer_tried.clear();
            self.votes_granted.clear();
            self.peers.clear();
            if was_leader {
                self.fail_pending_reads(effects);
                effects.push(RaftEffect::LeadershipLost {
                    leader_hint: self.leader_id,
                    current_term: self.current_term,
                });
            }
        }

        self.last_leader_heard_ms = Some(now_ms);
        self.reset_election_deadline(now_ms);

        // Check log matching at `prev_log_index`.
        let match_ok = if prev_log_index < self.snapshot_index {
            // Committed prefix <= snapshot_index is guaranteed consistent by Raft safety.
            // Verify any entry landing exactly on `snapshot_index` matches `snapshot_term`.
            entries
                .iter()
                .find(|e| e.index == self.snapshot_index)
                .is_none_or(|e| e.term == self.snapshot_term)
        } else {
            match self.term_at(prev_log_index) {
                None => {
                    let resp = RaftRpc::AppendEntriesResp {
                        term: self.current_term,
                        from: self.cfg.id,
                        success: false,
                        match_index: 0,
                        conflict_term: LeaderTerm(0),
                        conflict_index: self.last_log_index() + 1,
                        stopped: self.stopped_at.is_some(),
                        read_ctx,
                    };
                    self.send_or_persist_follower_resp(
                        hard_state_changed,
                        leader_id,
                        resp,
                        effects,
                    );
                    return;
                }
                Some(actual_term) if actual_term != prev_log_term => {
                    // O(1)-RTT conflict-term backtracking hint.
                    let mut first_idx = prev_log_index;
                    while first_idx > self.snapshot_index + 1
                        && self.term_at(first_idx - 1) == Some(actual_term)
                    {
                        first_idx -= 1;
                    }
                    let resp = RaftRpc::AppendEntriesResp {
                        term: self.current_term,
                        from: self.cfg.id,
                        success: false,
                        match_index: 0,
                        conflict_term: actual_term,
                        conflict_index: first_idx,
                        stopped: self.stopped_at.is_some(),
                        read_ctx,
                    };
                    self.send_or_persist_follower_resp(
                        hard_state_changed,
                        leader_id,
                        resp,
                        effects,
                    );
                    return;
                }
                Some(_) => true,
            }
        };

        if !match_ok {
            let resp = RaftRpc::AppendEntriesResp {
                term: self.current_term,
                from: self.cfg.id,
                success: false,
                match_index: 0,
                conflict_term: LeaderTerm(0),
                conflict_index: self.snapshot_index + 1,
                stopped: self.stopped_at.is_some(),
                read_ctx,
            };
            self.send_or_persist_follower_resp(hard_state_changed, leader_id, resp, effects);
            return;
        }

        // Compute `last_new_index`: highest index verified by THIS AppendEntries RPC.
        let last_new_index = entries
            .last()
            .map_or(prev_log_index, |e| e.index)
            .max(self.snapshot_index);

        // Append non-duplicate entries, truncating any conflicting suffix first.
        let mut truncate_after: Option<u64> = None;
        let mut appended_entries: Vec<LogEntry> = Vec::new();
        let mut config_changed = false;

        for entry in entries {
            if entry.index <= self.snapshot_index {
                continue;
            }
            if let Some(existing_term) = self.term_at(entry.index) {
                if existing_term != entry.term {
                    debug_assert!(
                        entry.index > self.commit_index,
                        "leader entry conflicted with committed entry at index {}",
                        entry.index
                    );
                    let keep_up_to = entry.index - 1;
                    let keep_len = (keep_up_to - self.snapshot_index) as usize;
                    self.log.truncate(keep_len);
                    self.persisted_index = self.persisted_index.min(keep_up_to);
                    self.invalidate_in_flight_above(keep_up_to);
                    truncate_after = Some(match truncate_after {
                        Some(prev) => prev.min(keep_up_to),
                        None => keep_up_to,
                    });
                    config_changed = true;
                } else {
                    // Already matches; Raft §5.3 forbids truncating subsequent entries.
                    continue;
                }
            }
            // Enforce strict contiguity.
            if entry.index != self.last_log_index() + 1 {
                break;
            }
            if entry.kind == EntryKind::ConfChange {
                config_changed = true;
            }
            appended_entries.push(entry.clone());
            self.log.push_back(entry);
        }

        if config_changed {
            self.rebuild_effective_config();
            effects.push(RaftEffect::ConfigChanged(self.config.clone()));
        }

        let ack_match = last_new_index.min(self.last_log_index());
        let need_new_persist =
            hard_state_changed || truncate_after.is_some() || !appended_entries.is_empty();
        let resp = RaftRpc::AppendEntriesResp {
            term: self.current_term,
            from: self.cfg.id,
            success: true,
            match_index: if need_new_persist {
                ack_match
            } else {
                ack_match.min(self.persisted_index)
            },
            conflict_term: LeaderTerm(0),
            conflict_index: 0,
            stopped: self.stopped_at.is_some(),
            read_ctx,
        };

        // Emit Persist / AppendEntriesResp BEFORE ApplyCommitted so the follower's
        // WAL writer thread and leader quorum RTT overlap with follower state-machine apply.
        if need_new_persist {
            let hs = hard_state_changed.then_some(HardState {
                term: self.current_term,
                voted_for: self.voted_for,
            });
            let new_last_idx = self.last_log_index();
            let cur_term = self.current_term;
            self.enqueue_persist(
                hs,
                truncate_after,
                appended_entries,
                None,
                Vec::new(),
                new_last_idx,
                vec![(cur_term, leader_id, resp)],
                effects,
            );
        } else if !self.is_hard_state_durable() {
            self.attach_deferred_rpc(self.current_term, leader_id, resp, effects);
        } else {
            // Heartbeat, ReadIndex probe or resend: answer now, claiming only what is durable.
            // The append that wrote any newer entries acknowledges them once they are synced.
            effects.push(RaftEffect::SendRpc {
                to: leader_id,
                rpc: resp,
            });
        }

        // Advance follower commit_index bounded by `last_new_index` (Raft Figure 2 rule 5).
        if leader_commit > self.commit_index {
            let new_commit = leader_commit.min(last_new_index).min(self.last_log_index());
            if new_commit > self.commit_index {
                self.commit_index = new_commit;
                if self
                    .pending_snapshot
                    .as_ref()
                    .is_some_and(|p| p.last_included_index <= new_commit)
                {
                    self.pending_snapshot = None;
                }
                self.emit_committed_applies(effects);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_append_entries_resp(
        &mut self,
        term: LeaderTerm,
        from: NodeId,
        success: bool,
        match_index: u64,
        conflict_term: LeaderTerm,
        conflict_index: u64,
        read_ctx: u64,
        stopped: bool,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if term > self.current_term {
            self.become_follower(term, None, now_ms, effects);
            return;
        }
        if self.role != Role::Leader || term != self.current_term {
            return;
        }
        // A stale-term rejection from an earlier leadership carries our current term
        // (because the follower had already moved on) with `success == false`, zero
        // conflict hints, and `read_ctx == 0`. It proves no contact for this leadership
        // and must not refresh check-quorum (`last_ack_ms`), rewind `next_index`, or
        // alter peer stop/health state.
        if !success && read_ctx == 0 && conflict_term.0 == 0 && conflict_index == 0 {
            return;
        }

        let conflict_term_last = if !success && conflict_term.0 != 0 {
            self.last_index_of_term(conflict_term)
        } else {
            None
        };

        let last_log_idx = self.last_log_index();
        let mut need_resend = false;
        let mut read_ctx_advanced = false;
        let ctx_sent_ms = self
            .read_ctx_sent
            .binary_search_by_key(&read_ctx, |&(ctx, _)| ctx)
            .ok()
            .map(|i| self.read_ctx_sent[i].1);

        if let Some(p) = self.peers.get_mut(&from) {
            if stopped {
                p.stopped = true;
                p.stopped_read_ctx = self.read_ctx_seq;
                p.healthy_in_term = false;
            } else if !p.stopped || read_ctx > p.stopped_read_ctx {
                p.stopped = false;
                p.healthy_in_term = true;
            }
            p.last_ack_ms = now_ms;
            if read_ctx > p.acked_read_ctx {
                p.acked_read_ctx = read_ctx;
                read_ctx_advanced = true;
                if ctx_sent_ms.is_some() {
                    p.lease_ack_ms = ctx_sent_ms;
                }
            }
            p.inflight_rpcs = p.inflight_rpcs.saturating_sub(1);

            if success {
                if match_index > p.match_index {
                    p.match_index = match_index;
                }
                if p.next_index <= p.match_index {
                    p.next_index = p.match_index + 1;
                }
                p.probe_mode = false;
                if p.next_index <= last_log_idx {
                    need_resend = true;
                }
            } else {
                // Fast O(1)-RTT rewind using conflict hints, never below `match_index + 1`.
                let rewind = if conflict_term.0 != 0 {
                    conflict_term_last.map_or(conflict_index, |idx| idx + 1)
                } else if conflict_index > 0 {
                    conflict_index
                } else {
                    p.next_index.saturating_sub(1).max(1)
                };
                let floor = p.match_index + 1;
                let target = rewind.max(floor).min(last_log_idx + 1);
                // Ignore stale out-of-order rejection if it wouldn't change `next_index`
                // while we are already making forward progress in Replicate mode.
                if p.probe_mode || target < p.next_index {
                    p.next_index = target;
                    p.probe_mode = true;
                    p.inflight_rpcs = 0;
                    need_resend = true;
                }
            }
        }

        if read_ctx_advanced {
            self.update_read_confirmations(effects);
        }
        if success {
            self.advance_commit(now_ms, effects);
        }
        if need_resend && self.role == Role::Leader {
            self.send_to_peer(from, false, now_ms, effects);
        }
        if self.role == Role::Leader {
            if let Some(at) = self.auto_transfer
                && at.target == from
                && self.peer_stopped(from)
            {
                self.auto_transfer = None;
                if self.lead_transferee == Some(from) {
                    self.lead_transferee = None;
                }
            }
            if success && self.lead_transferee == Some(from) {
                self.maybe_send_timeout_now(from, effects);
            }
            self.maybe_auto_transfer_leadership(now_ms, effects);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_install_snapshot(
        &mut self,
        term: LeaderTerm,
        leader_id: NodeId,
        last_included_index: u64,
        last_included_term: LeaderTerm,
        config: ClusterConfig,
        offset: u64,
        done: bool,
        data: Vec<u8>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if term < self.current_term {
            let resp = RaftRpc::InstallSnapshotResp {
                term: self.current_term,
                from: self.cfg.id,
                success: false,
                match_index: self.persisted_index,
                next_offset: 0,
            };
            if !self.is_hard_state_durable() {
                self.attach_deferred_rpc(self.current_term, leader_id, resp, effects);
            } else {
                effects.push(RaftEffect::SendRpc {
                    to: leader_id,
                    rpc: resp,
                });
            }
            return;
        }

        let mut hard_state_changed = false;
        if term > self.current_term {
            self.step_down_for_higher_term(term, Some(leader_id), now_ms, effects);
            hard_state_changed = true;
        } else if self.role != Role::Follower || self.leader_id != Some(leader_id) {
            let was_leader = self.role == Role::Leader;
            self.role = Role::Follower;
            self.leader_id = Some(leader_id);
            self.lead_transferee = None;
            self.auto_transfer = None;
            self.auto_transfer_tried.clear();
            self.votes_granted.clear();
            self.peers.clear();
            if was_leader {
                self.fail_pending_reads(effects);
                effects.push(RaftEffect::LeadershipLost {
                    leader_hint: self.leader_id,
                    current_term: self.current_term,
                });
            }
        }

        self.last_leader_heard_ms = Some(now_ms);
        self.reset_election_deadline(now_ms);

        // Stale snapshot (we already committed or snapshotted at/past it).
        // Never send `match_index` until both `current_term` and entries/snapshot
        // through `ack_match` are durable on disk.
        if last_included_index <= self.snapshot_index || last_included_index <= self.commit_index {
            let ack_match = self.commit_index.max(self.snapshot_index);
            if self
                .pending_snapshot
                .as_ref()
                .is_some_and(|p| p.last_included_index <= ack_match)
            {
                self.pending_snapshot = None;
            }
            let resp = RaftRpc::InstallSnapshotResp {
                term: self.current_term,
                from: self.cfg.id,
                success: true,
                match_index: ack_match,
                next_offset: 0,
            };
            if hard_state_changed {
                let cur_term = self.current_term;
                let persisted = self.persisted_index;
                self.enqueue_persist(
                    Some(HardState {
                        term: cur_term,
                        voted_for: self.voted_for,
                    }),
                    None,
                    Vec::new(),
                    None,
                    Vec::new(),
                    persisted,
                    vec![(cur_term, leader_id, resp)],
                    effects,
                );
            } else if ack_match > self.persisted_index || !self.is_hard_state_durable() {
                self.attach_deferred_rpc(self.current_term, leader_id, resp, effects);
            } else {
                effects.push(RaftEffect::SendRpc {
                    to: leader_id,
                    rpc: resp,
                });
            }
            return;
        }

        // Assemble multi-chunk snapshot (Raft §7), or take the single-chunk fast path.
        let (final_config, assembled_data) = if offset == 0 && done {
            if data.len() > MAX_TOTAL_SNAPSHOT_BYTES {
                let resp = RaftRpc::InstallSnapshotResp {
                    term: self.current_term,
                    from: self.cfg.id,
                    success: false,
                    match_index: 0,
                    next_offset: 0,
                };
                self.send_or_persist_follower_resp(hard_state_changed, leader_id, resp, effects);
                return;
            }
            self.pending_snapshot = None;
            (config, data)
        } else {
            // Check compatibility with any in-progress partial snapshot.
            if let Some(ref pending) = self.pending_snapshot {
                if last_included_index < pending.last_included_index {
                    // Delayed chunk from an older snapshot: ignore without disturbing `pending`.
                    let resp = RaftRpc::InstallSnapshotResp {
                        term: self.current_term,
                        from: self.cfg.id,
                        success: false,
                        match_index: 0,
                        next_offset: 0,
                    };
                    self.send_or_persist_follower_resp(
                        hard_state_changed,
                        leader_id,
                        resp,
                        effects,
                    );
                    return;
                }
                if last_included_index > pending.last_included_index
                    || last_included_term != pending.last_included_term
                    || term != pending.term
                {
                    // Superseding snapshot arrived mid-transfer: drop stale partial buffer.
                    self.pending_snapshot = None;
                }
            }

            if self.pending_snapshot.is_none() {
                if offset != 0 {
                    // Ask leader to restart from offset 0.
                    let resp = RaftRpc::InstallSnapshotResp {
                        term: self.current_term,
                        from: self.cfg.id,
                        success: true,
                        match_index: 0,
                        next_offset: 0,
                    };
                    self.send_or_persist_follower_resp(
                        hard_state_changed,
                        leader_id,
                        resp,
                        effects,
                    );
                    return;
                }
                if data.len() > MAX_TOTAL_SNAPSHOT_BYTES {
                    let resp = RaftRpc::InstallSnapshotResp {
                        term: self.current_term,
                        from: self.cfg.id,
                        success: false,
                        match_index: 0,
                        next_offset: 0,
                    };
                    self.send_or_persist_follower_resp(
                        hard_state_changed,
                        leader_id,
                        resp,
                        effects,
                    );
                    return;
                }
                let next_offset = data.len() as u64;
                self.pending_snapshot = Some(PendingSnapshot {
                    term,
                    last_included_index,
                    last_included_term,
                    config,
                    data,
                });
                let resp = RaftRpc::InstallSnapshotResp {
                    term: self.current_term,
                    from: self.cfg.id,
                    success: true,
                    match_index: 0,
                    next_offset,
                };
                self.send_or_persist_follower_resp(hard_state_changed, leader_id, resp, effects);
                return;
            }

            let pending = self.pending_snapshot.as_mut().unwrap();
            let expected_offset = pending.data.len() as u64;
            if offset != expected_offset {
                // Duplicate or out-of-order chunk: tell the leader our exact accepted offset.
                let resp = RaftRpc::InstallSnapshotResp {
                    term: self.current_term,
                    from: self.cfg.id,
                    success: true,
                    match_index: 0,
                    next_offset: expected_offset,
                };
                self.send_or_persist_follower_resp(hard_state_changed, leader_id, resp, effects);
                return;
            }
            let Some(new_len) = pending.data.len().checked_add(data.len()) else {
                self.pending_snapshot = None;
                let resp = RaftRpc::InstallSnapshotResp {
                    term: self.current_term,
                    from: self.cfg.id,
                    success: false,
                    match_index: 0,
                    next_offset: 0,
                };
                self.send_or_persist_follower_resp(hard_state_changed, leader_id, resp, effects);
                return;
            };
            if new_len > MAX_TOTAL_SNAPSHOT_BYTES {
                self.pending_snapshot = None;
                let resp = RaftRpc::InstallSnapshotResp {
                    term: self.current_term,
                    from: self.cfg.id,
                    success: false,
                    match_index: 0,
                    next_offset: 0,
                };
                self.send_or_persist_follower_resp(hard_state_changed, leader_id, resp, effects);
                return;
            }
            pending.data.extend_from_slice(&data);

            if !done {
                let next_offset = pending.data.len() as u64;
                let resp = RaftRpc::InstallSnapshotResp {
                    term: self.current_term,
                    from: self.cfg.id,
                    success: true,
                    match_index: 0,
                    next_offset,
                };
                self.send_or_persist_follower_resp(hard_state_changed, leader_id, resp, effects);
                return;
            }

            let completed = self.pending_snapshot.take().unwrap();
            (completed.config, completed.data)
        };

        // Preserve any matching log suffix strictly after `last_included_index`.
        if self.term_at(last_included_index) == Some(last_included_term) {
            let drop_count = (last_included_index - self.snapshot_index) as usize;
            for _ in 0..drop_count {
                self.log.pop_front();
            }
        } else {
            self.log.clear();
        }

        let shared_data: Arc<[u8]> = assembled_data.into();
        let total_len = shared_data.len() as u64;

        self.snapshot_index = last_included_index;
        self.snapshot_term = last_included_term;
        self.snapshot_config = final_config.clone();
        self.snapshot_data = Some(Arc::clone(&shared_data));
        self.commit_index = last_included_index;
        self.emitted_apply_index = last_included_index;
        self.persisted_index = 0;
        self.invalidate_all_in_flight_logs();

        self.rebuild_effective_config();
        effects.push(RaftEffect::ConfigChanged(self.config.clone()));

        let snap = Snapshot {
            last_included_index,
            last_included_term,
            config: final_config,
            data: shared_data,
        };
        effects.push(RaftEffect::InstallLocalSnapshot(snap.clone()));

        let suffix: Vec<LogEntry> = self.log.iter().cloned().collect();
        let cur_term = self.current_term;
        let resp = RaftRpc::InstallSnapshotResp {
            term: cur_term,
            from: self.cfg.id,
            success: true,
            match_index: last_included_index,
            next_offset: total_len,
        };

        self.enqueue_persist(
            Some(HardState {
                term: cur_term,
                voted_for: self.voted_for,
            }),
            None,
            Vec::new(),
            Some(snap),
            suffix,
            self.last_log_index(),
            vec![(cur_term, leader_id, resp)],
            effects,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn on_install_snapshot_resp(
        &mut self,
        term: LeaderTerm,
        from: NodeId,
        success: bool,
        match_index: u64,
        next_offset: u64,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if term > self.current_term {
            self.become_follower(term, None, now_ms, effects);
            return;
        }
        if self.role != Role::Leader || term != self.current_term {
            return;
        }
        let snap_index = self.snapshot_index;
        let snap_len = self.snapshot_data.as_ref().map_or(0, |d| d.len()) as u64;
        let mut need_resend = false;
        let mut completed = false;
        if let Some(p) = self.peers.get_mut(&from) {
            if !success && !p.snapshot_in_flight {
                return;
            }
            if success {
                p.last_ack_ms = now_ms;
            }
            p.snapshot_in_flight = false;
            p.inflight_rpcs = 0;
            if success {
                if match_index > p.match_index {
                    p.match_index = match_index;
                }
                if match_index >= snap_index && match_index > 0 {
                    p.next_index = p.match_index + 1;
                    p.snapshot_target_index = 0;
                    p.snapshot_offset = 0;
                    p.probe_mode = false;
                    completed = true;
                    if p.next_index <= self.last_log_index() {
                        need_resend = true;
                    }
                } else if p.next_index <= snap_index {
                    if p.next_index <= p.match_index {
                        p.next_index = p.match_index + 1;
                    }
                    if p.snapshot_target_index != snap_index {
                        // Leader compacted to a newer snapshot while this chunk was in flight.
                        p.snapshot_target_index = snap_index;
                        p.snapshot_offset = 0;
                    } else {
                        p.snapshot_offset = next_offset.min(snap_len);
                    }
                    need_resend = true;
                }
            } else if p.next_index <= snap_index {
                p.snapshot_offset = 0;
            }
        }
        if completed {
            self.advance_commit(now_ms, effects);
        }
        if need_resend && self.role == Role::Leader {
            self.send_to_peer(from, false, now_ms, effects);
        }
        if completed && self.role == Role::Leader && self.lead_transferee == Some(from) {
            self.maybe_send_timeout_now(from, effects);
        }
    }

    fn on_timeout_now(
        &mut self,
        term: LeaderTerm,
        _from: NodeId,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if term < self.current_term
            || !self.config.is_voter(self.cfg.id)
            || self.stopped_at.is_some()
        {
            return;
        }
        if self.role == Role::Leader && term == self.current_term {
            return;
        }
        if term > self.current_term {
            self.step_down_for_higher_term(term, None, now_ms, effects);
        }
        self.start_election_inner(true, now_ms, effects);
    }

    // --- Elections & role transitions ---

    fn start_pre_vote(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        self.role = Role::PreCandidate;
        self.votes_granted.clear();
        self.votes_granted.insert(self.cfg.id);
        self.reset_election_deadline(now_ms);

        if self.votes_granted.len() >= self.config.quorum_size() {
            self.start_election(now_ms, effects);
            return;
        }

        let targets: Vec<NodeId> = self
            .config
            .voters
            .iter()
            .copied()
            .filter(|&v| v != self.cfg.id)
            .collect();
        if !targets.is_empty() {
            effects.push(RaftEffect::BroadcastRpc {
                targets,
                rpc: RaftRpc::PreVote {
                    next_term: LeaderTerm(self.current_term.0 + 1),
                    candidate_id: self.cfg.id,
                    last_log_index: self.last_log_index(),
                    last_log_term: self.last_log_term(),
                },
            });
        }
    }

    fn start_election(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        self.start_election_inner(false, now_ms, effects);
    }

    fn start_election_inner(&mut self, force: bool, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        self.current_term = LeaderTerm(self.current_term.0 + 1);
        self.role = Role::Candidate;
        self.voted_for = Some(self.cfg.id);
        self.leader_id = None;
        self.lead_transferee = None;
        self.auto_transfer = None;
        self.auto_transfer_tried.clear();
        self.pending_snapshot = None;
        self.votes_granted.clear();
        self.votes_granted.insert(self.cfg.id);
        self.reset_election_deadline(now_ms);

        let cur_term = self.current_term;
        let req = RaftRpc::RequestVote {
            term: cur_term,
            candidate_id: self.cfg.id,
            last_log_index: self.last_log_index(),
            last_log_term: self.last_log_term(),
            force,
        };
        let deferred: Vec<(LeaderTerm, NodeId, RaftRpc)> = self
            .config
            .voters
            .iter()
            .copied()
            .filter(|&v| v != self.cfg.id)
            .map(|v| (cur_term, v, req.clone()))
            .collect();

        // Persist HardState(term, voted_for=self) BEFORE sending RequestVote or becoming leader.
        let persisted = self.persisted_index;
        self.enqueue_persist(
            Some(HardState {
                term: cur_term,
                voted_for: self.voted_for,
            }),
            None,
            Vec::new(),
            None,
            Vec::new(),
            persisted,
            deferred,
            effects,
        );
    }

    fn become_leader(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        self.role = Role::Leader;
        self.leader_id = Some(self.cfg.id);
        self.lead_transferee = None;
        self.auto_transfer = None;
        self.auto_transfer_tried.clear();
        self.lease_revoked_for_term = false;
        self.last_leader_heard_ms = None;
        self.leader_elected_ms = now_ms;
        self.last_heartbeat_sent_ms = now_ms;
        self.read_ctx_seq = 0;
        self.read_ctx_sent.clear();
        self.pending_reads.clear();
        self.pending_snapshot = None;

        let next_idx = self.last_log_index() + 1;
        self.peers.clear();
        for peer in self.config.all_peers(self.cfg.id) {
            self.peers.insert(
                peer,
                PeerProgress {
                    next_index: next_idx,
                    match_index: 0,
                    stopped: false,
                    stopped_read_ctx: 0,
                    healthy_in_term: false,
                    probe_mode: true,
                    inflight_rpcs: 0,
                    snapshot_in_flight: false,
                    snapshot_target_index: 0,
                    snapshot_offset: 0,
                    last_send_ms: now_ms,
                    last_ack_ms: now_ms,
                    acked_read_ctx: 0,
                    lease_ack_ms: None,
                },
            );
        }

        // Raft §5.4.2 / §8: append a Noop commit barrier in the new term immediately.
        let noop_index = self.last_log_index() + 1;
        let noop = LogEntry {
            index: noop_index,
            term: self.current_term,
            kind: EntryKind::Noop,
            payload: Vec::new(),
        };
        self.leader_noop_index = noop_index;
        self.log.push_back(noop.clone());

        self.next_read_ctx(now_ms);
        self.broadcast_new_entries(noop_index, now_ms, effects);

        self.enqueue_persist(
            None,
            None,
            vec![noop],
            None,
            Vec::new(),
            noop_index,
            Vec::new(),
            effects,
        );
    }

    fn step_down_for_higher_term(
        &mut self,
        new_term: LeaderTerm,
        leader: Option<NodeId>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        debug_assert!(new_term > self.current_term);
        let was_leader = self.role == Role::Leader;
        self.current_term = new_term;
        self.voted_for = None;
        self.role = Role::Follower;
        self.leader_id = leader;
        self.lead_transferee = None;
        self.auto_transfer = None;
        self.auto_transfer_tried.clear();
        self.pending_snapshot = None;
        self.votes_granted.clear();
        self.peers.clear();
        self.reset_election_deadline(now_ms);
        if was_leader {
            self.fail_pending_reads(effects);
            effects.push(RaftEffect::LeadershipLost {
                leader_hint: self.leader_id,
                current_term: self.current_term,
            });
        }
    }

    fn become_follower(
        &mut self,
        new_term: LeaderTerm,
        leader: Option<NodeId>,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        let term_changed = new_term > self.current_term;
        if term_changed {
            self.step_down_for_higher_term(new_term, leader, now_ms, effects);
            let persisted = self.persisted_index;
            self.enqueue_persist(
                Some(HardState {
                    term: self.current_term,
                    voted_for: self.voted_for,
                }),
                None,
                Vec::new(),
                None,
                Vec::new(),
                persisted,
                Vec::new(),
                effects,
            );
        } else {
            let was_leader = self.role == Role::Leader;
            self.role = Role::Follower;
            self.leader_id = leader;
            self.lead_transferee = None;
            self.auto_transfer = None;
            self.auto_transfer_tried.clear();
            self.votes_granted.clear();
            self.peers.clear();
            self.reset_election_deadline(now_ms);
            if was_leader {
                self.fail_pending_reads(effects);
                effects.push(RaftEffect::LeadershipLost {
                    leader_hint: self.leader_id,
                    current_term: self.current_term,
                });
            }
        }
    }

    // --- Replication & Commit ---

    fn broadcast_new_entries(
        &mut self,
        first_new_index: u64,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        let last_idx = self.last_log_index();
        let mut peer_ids: Vec<NodeId> = self.peers.keys().copied().collect();
        peer_ids.sort_unstable();

        // Fast path: broadcast one shared `AppendEntries` to all peers in Replicate mode
        // whose `next_index == first_new_index`.
        let mut fast_targets = Vec::new();
        let mut slow_targets = Vec::new();

        for pid in peer_ids {
            let p = &self.peers[&pid];
            if p.snapshot_in_flight || (p.probe_mode && p.inflight_rpcs > 0) {
                continue;
            }
            if !p.probe_mode
                && p.next_index == first_new_index
                && p.inflight_rpcs < MAX_INFLIGHT_RPCS
            {
                fast_targets.push(pid);
            } else {
                slow_targets.push(pid);
            }
        }

        if !fast_targets.is_empty() {
            // Chunk the new range into wire-safe `AppendEntries` RPCs bounded by
            // `MAX_APPEND_ENTRIES_BYTES` (always at least 1 entry) so frames can
            // never exceed `MAX_RAFT_FRAME_PAYLOAD`.
            let mut chunk_start = first_new_index;
            let mut chunks_sent = 0usize;
            let min_remaining_window = fast_targets
                .iter()
                .map(|pid| MAX_INFLIGHT_RPCS.saturating_sub(self.peers[pid].inflight_rpcs))
                .min()
                .unwrap_or(0);

            while chunk_start <= last_idx && chunks_sent < min_remaining_window {
                let prev_log_index = chunk_start - 1;
                let prev_log_term = self.term_at(prev_log_index).unwrap_or(LeaderTerm(0));
                let start_off = (chunk_start - self.snapshot_index - 1) as usize;
                let mut entries = Vec::new();
                let mut chunk_bytes = 0usize;
                for entry in self.log.iter().skip(start_off) {
                    let entry_wire_len = 22usize.saturating_add(entry.payload.len());
                    if !entries.is_empty()
                        && chunk_bytes.saturating_add(entry_wire_len) > MAX_APPEND_ENTRIES_BYTES
                    {
                        break;
                    }
                    chunk_bytes = chunk_bytes.saturating_add(entry_wire_len);
                    entries.push(entry.clone());
                }
                let sent_last = entries.last().map_or(prev_log_index, |e| e.index);
                let rpc = RaftRpc::AppendEntries {
                    term: self.current_term,
                    leader_id: self.cfg.id,
                    prev_log_index,
                    prev_log_term,
                    leader_commit: self.commit_index,
                    read_ctx: self.read_ctx_seq,
                    entries,
                };
                for &pid in &fast_targets {
                    if let Some(p) = self.peers.get_mut(&pid) {
                        p.next_index = sent_last + 1;
                        p.inflight_rpcs = p.inflight_rpcs.saturating_add(1);
                        p.last_send_ms = now_ms;
                    }
                }
                if fast_targets.len() == 1 {
                    effects.push(RaftEffect::SendRpc {
                        to: fast_targets[0],
                        rpc,
                    });
                } else {
                    effects.push(RaftEffect::BroadcastRpc {
                        targets: fast_targets.clone(),
                        rpc,
                    });
                }
                chunk_start = sent_last + 1;
                chunks_sent += 1;
            }
        }

        for pid in slow_targets {
            self.send_to_peer(pid, false, now_ms, effects);
        }
    }

    fn next_read_ctx(&mut self, now_ms: u64) -> u64 {
        self.read_ctx_seq += 1;
        let horizon = now_ms.saturating_sub(self.cfg.election_timeout_min_ms);
        while self
            .read_ctx_sent
            .front()
            .is_some_and(|&(_, t)| t < horizon)
        {
            self.read_ctx_sent.pop_front();
        }
        self.read_ctx_sent.push_back((self.read_ctx_seq, now_ms));
        self.read_ctx_seq
    }

    fn send_heartbeats_or_retries(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        self.next_read_ctx(now_ms);
        let mut peer_ids: Vec<NodeId> = self.peers.keys().copied().collect();
        peer_ids.sort_unstable();
        let pipeline_rewind_ms = self
            .cfg
            .election_timeout_min_ms
            .max(self.cfg.heartbeat_interval_ms * 4);
        for pid in peer_ids {
            if let Some(p) = self.peers.get_mut(&pid) {
                if p.snapshot_in_flight
                    && now_ms.saturating_sub(p.last_send_ms) >= pipeline_rewind_ms
                {
                    p.snapshot_in_flight = false;
                }
                // Recover from dropped pipelined packets only after a genuine silence window
                // (never rewind aggressively during normal batch/fdatasync bursts).
                if !p.probe_mode
                    && p.next_index > p.match_index + 1
                    && now_ms.saturating_sub(p.last_ack_ms) >= pipeline_rewind_ms
                {
                    p.next_index = p.match_index + 1;
                    p.probe_mode = true;
                    p.inflight_rpcs = 0;
                }
            }
            self.send_to_peer(pid, true, now_ms, effects);
        }
    }

    fn send_read_heartbeat(
        &mut self,
        pid: NodeId,
        ctx: u64,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        let Some(p) = self.peers.get(&pid) else {
            return;
        };
        let prev_log_index = p.match_index.max(self.snapshot_index);
        let prev_log_term = self.term_at(prev_log_index).unwrap_or(self.snapshot_term);
        effects.push(RaftEffect::SendRpc {
            to: pid,
            rpc: RaftRpc::AppendEntries {
                term: self.current_term,
                leader_id: self.cfg.id,
                prev_log_index,
                prev_log_term,
                leader_commit: self.commit_index,
                read_ctx: ctx,
                entries: Vec::new(),
            },
        });
        if let Some(p) = self.peers.get_mut(&pid) {
            p.inflight_rpcs = p.inflight_rpcs.saturating_add(1);
            p.last_send_ms = now_ms;
        }
    }

    fn send_to_peer(
        &mut self,
        pid: NodeId,
        force_heartbeat: bool,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        let Some(p) = self.peers.get(&pid) else {
            return;
        };
        if p.snapshot_in_flight {
            return;
        }
        let next_idx = p.next_index;
        let probe_mode = p.probe_mode;

        if next_idx <= self.snapshot_index {
            // Peer needs compacted prefix -> send next InstallSnapshot chunk (Raft §7).
            let snap_data = self.snapshot_data.as_deref().unwrap_or(&[]);
            let total_len = snap_data.len();
            let chunk_size = self.effective_snapshot_chunk_bytes();

            let mut offset = {
                let p = self.peers.get_mut(&pid).unwrap();
                if p.snapshot_target_index != self.snapshot_index {
                    p.snapshot_target_index = self.snapshot_index;
                    p.snapshot_offset = 0;
                }
                (p.snapshot_offset as usize).min(total_len)
            };
            if total_len > 0 && offset >= total_len {
                offset = total_len.saturating_sub(chunk_size);
            }
            let end = offset.saturating_add(chunk_size).min(total_len);
            let done = end >= total_len;
            let data = snap_data[offset..end].to_vec();

            effects.push(RaftEffect::SendRpc {
                to: pid,
                rpc: RaftRpc::InstallSnapshot {
                    term: self.current_term,
                    leader_id: self.cfg.id,
                    last_included_index: self.snapshot_index,
                    last_included_term: self.snapshot_term,
                    config: self.snapshot_config.clone(),
                    offset: offset as u64,
                    done,
                    data,
                },
            });
            if let Some(p) = self.peers.get_mut(&pid) {
                p.snapshot_in_flight = true;
                p.inflight_rpcs = 1;
                p.last_send_ms = now_ms;
            }
            return;
        }

        let last_idx = self.last_log_index();
        if next_idx > last_idx && !force_heartbeat {
            return;
        }

        let prev_log_index = next_idx - 1;
        let prev_log_term = self.term_at(prev_log_index).unwrap_or(LeaderTerm(0));
        let max_entries = if probe_mode {
            PROBE_MAX_ENTRIES
        } else {
            REPLICATE_MAX_ENTRIES
        };
        let entries: Vec<LogEntry> = if next_idx <= last_idx {
            let start_off = (next_idx - self.snapshot_index - 1) as usize;
            let mut out = Vec::new();
            let mut chunk_bytes = 0usize;
            for entry in self.log.iter().skip(start_off).take(max_entries) {
                let entry_wire_len = 22usize.saturating_add(entry.payload.len());
                if !out.is_empty()
                    && chunk_bytes.saturating_add(entry_wire_len) > MAX_APPEND_ENTRIES_BYTES
                {
                    break;
                }
                chunk_bytes = chunk_bytes.saturating_add(entry_wire_len);
                out.push(entry.clone());
            }
            out
        } else {
            Vec::new()
        };
        let sent_last = entries.last().map_or(prev_log_index, |e| e.index);

        effects.push(RaftEffect::SendRpc {
            to: pid,
            rpc: RaftRpc::AppendEntries {
                term: self.current_term,
                leader_id: self.cfg.id,
                prev_log_index,
                prev_log_term,
                leader_commit: self.commit_index,
                read_ctx: self.read_ctx_seq,
                entries,
            },
        });

        if let Some(p) = self.peers.get_mut(&pid) {
            if !probe_mode && sent_last >= p.next_index {
                p.next_index = sent_last + 1;
            }
            p.inflight_rpcs = p.inflight_rpcs.saturating_add(1);
            p.last_send_ms = now_ms;
        }
    }

    fn advance_commit(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        if self.role != Role::Leader {
            return;
        }
        let mut voter_matches = Vec::with_capacity(self.config.voters.len());
        for &vid in &self.config.voters {
            if vid == self.cfg.id {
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
            self.emit_committed_applies(effects);

            // Raft §6: if leader removed itself from the voting set and that ConfChange
            // has now committed, broadcast the commit index and gracefully step down.
            if !self.config.is_voter(self.cfg.id) && self.commit_index >= self.last_config_index {
                self.send_heartbeats_or_retries(now_ms, effects);
                self.become_follower(self.current_term, None, now_ms, effects);
            }
        }
    }

    fn emit_committed_applies(&mut self, effects: &mut Vec<RaftEffect>) {
        if self.stopped_at.is_some() || self.commit_index <= self.emitted_apply_index {
            return;
        }
        let start = (self.emitted_apply_index + 1).max(self.snapshot_index + 1);
        let mut batch = Vec::new();
        if start <= self.commit_index {
            let start_off = (start - self.snapshot_index - 1) as usize;
            let count = (self.commit_index - start + 1) as usize;
            for entry in self.log.iter().skip(start_off).take(count) {
                batch.push(entry.clone());
            }
        }
        self.emitted_apply_index = self.commit_index;
        effects.push(RaftEffect::ApplyCommitted {
            up_to_index: self.commit_index,
            entries: batch,
        });
    }

    // --- ReadIndex helpers ---

    fn update_read_confirmations(&mut self, effects: &mut Vec<RaftEffect>) {
        let quorum = self.config.quorum_size();
        for pr in &mut self.pending_reads {
            if pr.confirmed {
                continue;
            }
            let mut acks = 0usize;
            for &vid in &self.config.voters {
                if vid == self.cfg.id
                    || self
                        .peers
                        .get(&vid)
                        .is_some_and(|p| p.acked_read_ctx >= pr.ctx)
                {
                    acks += 1;
                }
            }
            if acks >= quorum {
                pr.confirmed = true;
            }
        }
        self.maybe_complete_reads(effects);
    }

    fn maybe_complete_reads(&mut self, effects: &mut Vec<RaftEffect>) {
        let mut remaining = VecDeque::new();
        while let Some(pr) = self.pending_reads.pop_front() {
            if let Some(index) = self.stopped_at {
                effects.push(RaftEffect::CompleteReadIndex {
                    req_id: pr.req_id,
                    result: Err(RaftError::StateMachineStopped(index)),
                });
            } else if pr.confirmed && self.applied_index >= pr.read_index {
                effects.push(RaftEffect::CompleteReadIndex {
                    req_id: pr.req_id,
                    result: Ok(pr.read_index),
                });
            } else {
                remaining.push_back(pr);
            }
        }
        self.pending_reads = remaining;
    }

    fn fail_pending_reads(&mut self, effects: &mut Vec<RaftEffect>) {
        let err = RaftError::NotLeader {
            leader_hint: self.leader_id,
            current_term: self.current_term,
        };
        while let Some(pr) = self.pending_reads.pop_front() {
            effects.push(RaftEffect::CompleteReadIndex {
                req_id: pr.req_id,
                result: Err(err.clone()),
            });
        }
    }

    // --- Config & persistence helpers ---

    fn apply_config_immediately(
        &mut self,
        index: u64,
        cfg: ClusterConfig,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
        if self.role == Role::Leader {
            for peer in cfg.all_peers(self.cfg.id) {
                self.peers.entry(peer).or_insert_with(|| PeerProgress {
                    next_index: 1,
                    match_index: 0,
                    stopped: false,
                    stopped_read_ctx: 0,
                    healthy_in_term: false,
                    probe_mode: true,
                    inflight_rpcs: 0,
                    snapshot_in_flight: false,
                    snapshot_target_index: 0,
                    snapshot_offset: 0,
                    last_send_ms: now_ms.saturating_sub(self.cfg.heartbeat_interval_ms),
                    last_ack_ms: now_ms,
                    acked_read_ctx: 0,
                    lease_ack_ms: None,
                });
            }
            let active: HashSet<NodeId> = cfg.all_peers(self.cfg.id).into_iter().collect();
            self.peers.retain(|pid, _| active.contains(pid));
        }
        self.config = cfg.clone();
        self.last_config_index = index;
        effects.push(RaftEffect::ConfigChanged(cfg));
    }

    fn rebuild_effective_config(&mut self) {
        let mut cfg = self.snapshot_config.clone();
        let mut last_idx = self.snapshot_index;
        for entry in &self.log {
            if entry.kind == EntryKind::ConfChange
                && let Ok(decoded) = ClusterConfig::decode(&entry.payload)
            {
                cfg = decoded;
                last_idx = entry.index;
            }
        }
        self.config = cfg;
        self.last_config_index = last_idx;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn dummy_addr(id: NodeId) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 10_000 + id as u16)
    }

    fn test_config(
        id: NodeId,
        heartbeat_ms: u64,
        election_min_ms: u64,
        election_max_ms: u64,
        lease_reads: bool,
    ) -> RaftCoreConfig {
        let mut cfg = RaftCoreConfig::new(id);
        cfg.heartbeat_interval_ms = heartbeat_ms;
        cfg.election_timeout_min_ms = election_min_ms;
        cfg.election_timeout_max_ms = election_max_ms;
        cfg.check_quorum_timeout_ms = election_max_ms * 2;
        cfg.lease_reads = lease_reads;
        cfg
    }

    /// Process local persistence and apply effects on a single node, returning outbound RPCs.
    fn drain_local_effects(
        node: &mut RaftCore,
        effects: Vec<RaftEffect>,
        now_ms: u64,
    ) -> Vec<(NodeId, RaftRpc)> {
        let mut out_rpcs = Vec::new();
        let mut queue: VecDeque<RaftEffect> = effects.into();
        while let Some(eff) = queue.pop_front() {
            match eff {
                RaftEffect::SendRpc { to, rpc } => out_rpcs.push((to, rpc)),
                RaftEffect::BroadcastRpc { targets, rpc } => {
                    for to in targets {
                        out_rpcs.push((to, rpc.clone()));
                    }
                }
                RaftEffect::Persist(req) => {
                    let mut more = Vec::new();
                    node.on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        now_ms,
                        &mut more,
                    );
                    queue.extend(more);
                }
                RaftEffect::ApplyCommitted { up_to_index, .. } => {
                    let mut more = Vec::new();
                    node.on_applied(up_to_index, &mut more);
                    queue.extend(more);
                }
                RaftEffect::InstallLocalSnapshot(snap) => {
                    let mut more = Vec::new();
                    node.on_snapshot_restored(snap.last_included_index, None, &mut more)
                        .unwrap();
                    queue.extend(more);
                }
                RaftEffect::CompleteReadIndex { .. }
                | RaftEffect::ConfigChanged(_)
                | RaftEffect::LeadershipLost { .. } => {}
            }
        }
        out_rpcs
    }

    /// Deliver a set of RPCs between node 2 (leader) and node 3 (healthy follower),
    /// collecting all RPCs addressed to node 1 (the isolated/probe peer) instead of delivering them.
    fn pump_leader_and_node3(
        node2: &mut RaftCore,
        node3: &mut RaftCore,
        initial_rpcs: Vec<(NodeId, RaftRpc)>,
        now_ms: u64,
        rpcs_to_node1: &mut Vec<RaftRpc>,
    ) {
        let mut in_flight: VecDeque<(NodeId, RaftRpc)> = initial_rpcs.into();
        while let Some((to, rpc)) = in_flight.pop_front() {
            match to {
                1 => rpcs_to_node1.push(rpc),
                2 => {
                    let mut eff = Vec::new();
                    node2.handle_rpc(rpc, now_ms, &mut eff);
                    in_flight.extend(drain_local_effects(node2, eff, now_ms));
                }
                3 => {
                    let mut eff = Vec::new();
                    node3.handle_rpc(rpc, now_ms, &mut eff);
                    in_flight.extend(drain_local_effects(node3, eff, now_ms));
                }
                _ => {}
            }
        }
    }

    #[test]
    fn raft_stop_transfer_skips_higher_match() {
        let (_, mut leader, _, now) = elect_node2_with_node1_dropped(25, 100, 200, false);
        let matched = leader.peer_match_index(3).unwrap();
        assert!(matched > leader.peer_match_index(1).unwrap());
        leader.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term: leader.current_term(),
                from: 3,
                success: true,
                match_index: matched,
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: 0,
                stopped: true,
            },
            now,
            &mut Vec::new(),
        );
        assert_eq!(
            leader.start_transfer_leadership(None, now, &mut Vec::new()),
            Ok(1)
        );
    }

    #[test]
    fn raft_stop_late_healthy_reply() {
        let (_, mut leader, _, now) = elect_node2_with_node1_dropped(25, 100, 200, false);
        let term = leader.current_term();
        let mut effects = Vec::new();
        let (index, _) = leader
            .propose_conf_change(
                ConfChange::AddLearner {
                    node_id: 4,
                    addr: dummy_addr(4),
                },
                now,
                &mut effects,
            )
            .unwrap();
        drain_local_effects(&mut leader, effects, now);
        let ack = |from, read_ctx, stopped| RaftRpc::AppendEntriesResp {
            term,
            from,
            read_ctx,
            stopped,
            success: true,
            match_index: index,
            conflict_term: LeaderTerm(0),
            conflict_index: 0,
        };
        let mut effects = Vec::new();
        leader.send_heartbeats_or_retries(now, &mut effects);
        let older = leader.read_ctx_seq;
        leader.send_heartbeats_or_retries(now, &mut effects);
        let current = leader.read_ctx_seq;
        assert!(current > older);
        for peer in [3, 4] {
            leader.handle_rpc(ack(peer, older, true), now, &mut effects);
        }
        assert_eq!(leader.commit_index(), index);
        let promote = ConfChange::PromoteLearner { node_id: 4 };
        for ctx in [older, current] {
            for peer in [3, 4] {
                leader.handle_rpc(ack(peer, ctx, false), now, &mut effects);
            }
            assert_eq!(
                leader.start_transfer_leadership(None, now, &mut effects),
                Ok(1),
                "healthy context {ctx}"
            );
            leader.abort_transfer_leadership();
            assert!(
                matches!(leader.propose_conf_change(promote.clone(), now, &mut effects),
                Err(RaftError::InvalidConfig(s)) if s.contains("stopped"))
            );
        }
        leader.send_heartbeats_or_retries(now, &mut effects);
        let fresh = leader.read_ctx_seq;
        assert!(fresh > current);
        for peer in [3, 4] {
            leader.handle_rpc(ack(peer, fresh, false), now, &mut effects);
        }
        assert_eq!(
            leader.start_transfer_leadership(None, now, &mut effects),
            Ok(3)
        );
        leader.abort_transfer_leadership();
        leader
            .propose_conf_change(promote, now, &mut effects)
            .unwrap();
    }

    /// Elect node 2 as leader in a 3-node cluster with node 3's vote, dropping all RPCs
    /// to node 1 so node 1 remains in `probe_mode = true, inflight_rpcs = 1` after the
    /// leader's initial `AppendEntries(noop)`.
    fn elect_node2_with_node1_dropped(
        heartbeat_ms: u64,
        election_min_ms: u64,
        election_max_ms: u64,
        lease_reads: bool,
    ) -> (RaftCore, RaftCore, RaftCore, u64) {
        let cluster = ClusterConfig::voters_only(vec![
            (1, dummy_addr(1)),
            (2, dummy_addr(2)),
            (3, dummy_addr(3)),
        ]);
        let node1 = RaftCore::new(
            test_config(
                1,
                heartbeat_ms,
                election_min_ms,
                election_max_ms,
                lease_reads,
            ),
            cluster.clone(),
            RecoveredState::default(),
            0,
        );
        let mut node2 = RaftCore::new(
            test_config(
                2,
                heartbeat_ms,
                election_min_ms,
                election_max_ms,
                lease_reads,
            ),
            cluster.clone(),
            RecoveredState::default(),
            0,
        );
        let mut node3 = RaftCore::new(
            test_config(
                3,
                heartbeat_ms,
                election_min_ms,
                election_max_ms,
                lease_reads,
            ),
            cluster,
            RecoveredState::default(),
            0,
        );

        // Advance past node 2's election deadline and node 3's start-up vote refusal window.
        let elect_ms = node2.next_deadline_ms().max(election_min_ms);
        let mut eff = Vec::new();
        node2.tick(elect_ms, &mut eff);
        let rpcs = drain_local_effects(&mut node2, eff, elect_ms);
        let mut dropped_for_1 = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, elect_ms, &mut dropped_for_1);

        assert_eq!(node2.role(), Role::Leader, "node 2 must be elected leader");
        assert!(
            node2.commit_index() >= node2.leader_noop_index,
            "node 2 must commit its election noop with node 3"
        );
        assert_eq!(
            node2.applied_index(),
            node2.commit_index(),
            "node 2 must apply its election noop"
        );
        let p1 = &node2.peers[&1];
        assert!(p1.probe_mode, "node 1 must still be in probe_mode");
        assert_eq!(
            p1.inflight_rpcs, 1,
            "node 1 must have the dropped initial noop AppendEntries in flight"
        );

        (node1, node2, node3, elect_ms)
    }

    fn read_heartbeat_to_node1(leader: &mut RaftCore, req_id: u64, now: u64) -> RaftRpc {
        let mut effects = Vec::new();
        leader.read_index(req_id, now, &mut effects);
        effects
            .into_iter()
            .find_map(|effect| match effect {
                RaftEffect::SendRpc { to: 1, rpc } => Some(rpc),
                _ => None,
            })
            .unwrap()
    }

    fn stale_rejection_and_read_round() -> (RaftCore, RaftCore, RaftRpc, RaftRpc, u64) {
        let (mut follower, mut leader, mut other, start) =
            elect_node2_with_node1_dropped(50, 200, 400, true);
        let old_heartbeat = read_heartbeat_to_node1(&mut leader, 1, start);

        let mut effects = Vec::new();
        let timeout = start + leader.cfg.check_quorum_timeout_ms + 1;
        leader.tick(timeout, &mut effects);
        assert_eq!(leader.role(), Role::Follower);
        effects.clear();
        let election = leader.next_deadline_ms();
        leader.tick(election, &mut effects);
        let rpcs = drain_local_effects(&mut leader, effects, election);
        pump_leader_and_node3(&mut leader, &mut other, rpcs, election, &mut Vec::new());
        assert!(leader.is_leader());
        assert_eq!(leader.current_term(), LeaderTerm(2));

        // Node 1 learns term 2 from node 3 before it hears from node 2 again.
        let mut effects = Vec::new();
        follower.tick(election, &mut effects);
        let (_, pre_vote) = drain_local_effects(&mut follower, effects, election)
            .into_iter()
            .find(|(to, _)| *to == 3)
            .unwrap();
        let mut effects = Vec::new();
        other.handle_rpc(pre_vote, election, &mut effects);
        let (_, denial) = drain_local_effects(&mut other, effects, election)
            .pop()
            .unwrap();
        let mut effects = Vec::new();
        follower.handle_rpc(denial, election, &mut effects);
        drain_local_effects(&mut follower, effects, election);
        assert_eq!(follower.current_term(), LeaderTerm(2));

        let mut effects = Vec::new();
        follower.handle_rpc(old_heartbeat.clone(), election, &mut effects);
        let (_, rejection) = drain_local_effects(&mut follower, effects, election)
            .pop()
            .unwrap();
        assert!(matches!(
            rejection,
            RaftRpc::AppendEntriesResp {
                term: LeaderTerm(2),
                success: false,
                ..
            }
        ));

        let now = leader.lease_until_ms().unwrap() + 1;
        let heartbeat = read_heartbeat_to_node1(&mut leader, 2, now);
        assert!(matches!((&old_heartbeat, &heartbeat), (
            RaftRpc::AppendEntries { term: LeaderTerm(1), read_ctx: old, .. },
            RaftRpc::AppendEntries { term: LeaderTerm(2), read_ctx: new, .. }
        ) if old == new));
        (leader, follower, rejection, heartbeat, now)
    }

    #[test]
    fn stale_term_rejection_does_not_confirm_a_read_round() {
        let (mut leader, mut follower, rejection, heartbeat, now) =
            stale_rejection_and_read_round();
        let mut effects = Vec::new();
        leader.handle_rpc(rejection, now, &mut effects);
        let completed = |effect: &RaftEffect| {
            matches!(
                effect,
                RaftEffect::CompleteReadIndex {
                    req_id: 2,
                    result: Ok(_)
                }
            )
        };
        assert!(
            !effects.iter().any(completed),
            "old heartbeat completed the new ReadIndex"
        );
        assert!(
            leader
                .pending_reads
                .iter()
                .any(|read| read.req_id == 2 && !read.confirmed)
        );

        effects.clear();
        follower.handle_rpc(heartbeat, now, &mut effects);
        let (_, reply) = drain_local_effects(&mut follower, effects, now)
            .pop()
            .unwrap();
        let mut effects = Vec::new();
        leader.handle_rpc(reply, now, &mut effects);
        assert!(effects.iter().any(completed));
    }

    #[test]
    fn stale_term_rejection_does_not_extend_the_lease() {
        let (mut leader, _, rejection, _, now) = stale_rejection_and_read_round();
        let expired = leader.lease_until_ms();
        assert!(expired.is_some_and(|until| until < now));
        leader.handle_rpc(rejection, now, &mut Vec::new());
        assert_eq!(
            leader.lease_until_ms(),
            expired,
            "old heartbeat renewed the lease"
        );
    }

    #[test]
    fn stale_term_append_rejection_does_not_refresh_check_quorum() {
        let (mut leader, _, rejection, _, _) = stale_rejection_and_read_round();
        let elected = leader.leader_elected_ms;
        let timeout = leader.cfg.check_quorum_timeout_ms;
        // Three late stale-term append rejections during the check-quorum window must not
        // refresh `last_ack_ms` and keep an isolated leader in its role past one window.
        for step in 1..=3u64 {
            let t = elected + step * (timeout / 4);
            leader.handle_rpc(rejection.clone(), t, &mut Vec::new());
            leader.tick(t, &mut Vec::new());
            assert_eq!(leader.role(), Role::Leader);
        }
        leader.tick(elected + timeout + 1, &mut Vec::new());
        assert_eq!(
            leader.role(),
            Role::Follower,
            "stale-term append rejections kept an isolated leader past check_quorum_timeout_ms"
        );
    }

    #[test]
    fn stale_term_snapshot_rejection_does_not_refresh_check_quorum() {
        let (mut leader, mut follower, _, _, now) = stale_rejection_and_read_round();
        let old_snap = RaftRpc::InstallSnapshot {
            term: LeaderTerm(1),
            leader_id: leader.id(),
            last_included_index: 1,
            last_included_term: LeaderTerm(1),
            config: leader.config().clone(),
            offset: 0,
            done: true,
            data: Vec::new(),
        };
        let mut effects = Vec::new();
        follower.handle_rpc(old_snap, now, &mut effects);
        let (_, rejection) = drain_local_effects(&mut follower, effects, now)
            .pop()
            .unwrap();
        assert!(matches!(
            rejection,
            RaftRpc::InstallSnapshotResp {
                term: LeaderTerm(2),
                success: false,
                ..
            }
        ));

        let elected = leader.leader_elected_ms;
        let timeout = leader.cfg.check_quorum_timeout_ms;
        for step in 1..=3u64 {
            let t = elected + step * (timeout / 4);
            leader.handle_rpc(rejection.clone(), t, &mut Vec::new());
            leader.tick(t, &mut Vec::new());
            assert_eq!(leader.role(), Role::Leader);
        }
        leader.tick(elected + timeout + 1, &mut Vec::new());
        assert_eq!(
            leader.role(),
            Role::Follower,
            "stale-term snapshot rejections kept an isolated leader past check_quorum_timeout_ms"
        );
    }

    #[test]
    fn continuous_propose_batch_does_not_starve_probe_peer_retries() {
        let heartbeat_ms = 50;
        let (mut node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);

        let mut retry_times_to_node1 = Vec::new();
        let mut now_ms = start_ms;

        // Step by 10 ms for 1,000 ms (20 heartbeat intervals), proposing and ticking every step.
        for step in 1..=100u64 {
            now_ms = start_ms + step * 10;
            let mut eff = Vec::new();
            node2
                .propose_batch(
                    vec![format!("k{step}").into_bytes()],
                    None,
                    now_ms,
                    &mut eff,
                )
                .expect("propose_batch on leader");
            node2.tick(now_ms, &mut eff);

            let rpcs = drain_local_effects(&mut node2, eff, now_ms);
            let mut to_node1 = Vec::new();
            pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_node1);

            let append_count = to_node1
                .iter()
                .filter(|rpc| matches!(rpc, RaftRpc::AppendEntries { .. }))
                .count();
            if append_count > 0 {
                retry_times_to_node1.push(now_ms - start_ms);
            }
        }

        // Exactly 20 retries at 50, 100, ..., 1000 ms.
        let expected: Vec<u64> = (1..=20).map(|i| i * heartbeat_ms).collect();
        assert_eq!(
            retry_times_to_node1, expected,
            "continuous propose_batch must not starve heartbeat retries to probe-mode peer 1"
        );
        assert_eq!(
            node2.commit_index(),
            101,
            "all 100 proposals + noop must commit on node 2 + node 3"
        );

        // Now heal node 1 and verify it catches up on the next heartbeat tick.
        now_ms += heartbeat_ms;
        let mut eff = Vec::new();
        node2.tick(now_ms, &mut eff);
        let mut in_flight: VecDeque<(NodeId, RaftRpc)> =
            drain_local_effects(&mut node2, eff, now_ms).into();
        while let Some((to, rpc)) = in_flight.pop_front() {
            let target = match to {
                1 => &mut node1,
                2 => &mut node2,
                3 => &mut node3,
                _ => continue,
            };
            let mut step_eff = Vec::new();
            target.handle_rpc(rpc, now_ms, &mut step_eff);
            in_flight.extend(drain_local_effects(target, step_eff, now_ms));
        }
        assert_eq!(
            node1.last_log_index(),
            node2.commit_index(),
            "node 1 must catch up to leader commit_index once healed"
        );
    }

    #[test]
    fn continuous_propose_batch_keeps_leader_lease_refreshed() {
        let heartbeat_ms = 50;
        let election_min_ms = 200;
        let election_max_ms = 400;
        let (_node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, election_min_ms, election_max_ms, true);

        // Initial lease from the election noop heartbeat is valid.
        let initial_lease = node2
            .lease_until_ms()
            .expect("leader lease should be valid after election noop");
        assert!(initial_lease > start_ms);

        // Step by 10 ms for 1,000 ms (5 election timeouts) under continuous proposals.
        for step in 1..=100u64 {
            let now_ms = start_ms + step * 10;
            let mut eff = Vec::new();
            node2
                .propose_batch(
                    vec![format!("v{step}").into_bytes()],
                    None,
                    now_ms,
                    &mut eff,
                )
                .expect("propose_batch on leader");
            node2.tick(now_ms, &mut eff);

            let rpcs = drain_local_effects(&mut node2, eff, now_ms);
            let mut to_node1 = Vec::new();
            pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_node1);

            let lease_until = node2
                .lease_until_ms()
                .expect("leader lease must remain present under continuous writes");
            assert!(
                lease_until > now_ms,
                "leader lease expired at now_ms={now_ms} (lease_until={lease_until}) under continuous writes"
            );
        }

        let final_now = start_ms + 1_000;
        assert!(
            node2.lease_until_ms().unwrap() > final_now + 100,
            "leader lease must have been refreshed near the end of the 1,000 ms window"
        );
    }

    #[test]
    fn continuous_propose_batch_does_not_starve_snapshot_timeout_recovery() {
        let heartbeat_ms = 50;
        let election_min_ms = 150;
        // pipeline_rewind_ms = max(150, 50 * 4) = 200 ms.
        let expected_rewind_ms = 200;
        let (_node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, election_min_ms, 300, false);

        // Commit a few entries on node 2 + node 3 and compact node 2 so node 1 needs a snapshot.
        let mut now_ms = start_ms + 10;
        let mut eff = Vec::new();
        node2
            .propose_batch(vec![b"a".to_vec(), b"b".to_vec()], None, now_ms, &mut eff)
            .expect("propose");
        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut dropped = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

        let compact_idx = node2.applied_index();
        assert!(compact_idx >= 3);
        let mut compact_eff = Vec::new();
        assert!(
            node2
                .compact(compact_idx, b"snap-bytes".to_vec(), &mut compact_eff)
                .expect("compact")
        );
        let _ = drain_local_effects(&mut node2, compact_eff, now_ms);

        // Force node 1's next_index <= snapshot_index (as happens after a conflict reject)
        // and trigger the initial InstallSnapshot on the first heartbeat tick.
        node2.peers.get_mut(&1).unwrap().next_index = 1;
        now_ms = start_ms + heartbeat_ms;
        let mut init_eff = Vec::new();
        node2.tick(now_ms, &mut init_eff);
        let init_rpcs = drain_local_effects(&mut node2, init_eff, now_ms);
        let mut init_to_1 = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, init_rpcs, now_ms, &mut init_to_1);
        assert!(
            init_to_1
                .iter()
                .any(|rpc| matches!(rpc, RaftRpc::InstallSnapshot { .. })),
            "initial InstallSnapshot must be sent to lagging peer 1"
        );
        assert!(
            node2.peers[&1].snapshot_in_flight,
            "peer 1 must now have snapshot_in_flight=true"
        );

        // Drop the initial InstallSnapshot, then drive continuous proposals every 10 ms for 600 ms.
        let snap_sent_ms = now_ms;
        let mut snapshot_retry_offsets = Vec::new();
        for step in 1..=60u64 {
            now_ms = snap_sent_ms + step * 10;
            let mut step_eff = Vec::new();
            node2
                .propose_batch(
                    vec![format!("w{step}").into_bytes()],
                    None,
                    now_ms,
                    &mut step_eff,
                )
                .expect("propose_batch");
            node2.tick(now_ms, &mut step_eff);
            let rpcs = drain_local_effects(&mut node2, step_eff, now_ms);
            let mut to_1 = Vec::new();
            pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_1);
            if to_1
                .iter()
                .any(|rpc| matches!(rpc, RaftRpc::InstallSnapshot { .. }))
            {
                snapshot_retry_offsets.push(now_ms - snap_sent_ms);
            }
        }

        // Snapshot timeout recovery must fire at 200, 400, 600 ms (not starved, and not spammed every 50 ms).
        assert_eq!(
            snapshot_retry_offsets,
            vec![
                expected_rewind_ms,
                expected_rewind_ms * 2,
                expected_rewind_ms * 3
            ],
            "snapshot_in_flight timeout recovery must fire at pipeline_rewind_ms intervals under continuous writes"
        );
    }

    #[test]
    fn propose_conf_change_does_not_starve_heartbeat_retries() {
        let heartbeat_ms = 50;
        let (_node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);

        let mut retry_times_to_node1 = Vec::new();

        // Every 10 ms for 300 ms (6 heartbeat intervals), issue a ConfChange (faster than
        // heartbeat_interval_ms = 50) + tick, committing each ConfChange with node 3.
        for step in 1..=30u64 {
            let now_ms = start_ms + step * 10;
            let mut eff = Vec::new();
            let learner_id = 100 + step;
            node2
                .propose_conf_change(
                    ConfChange::AddLearner {
                        node_id: learner_id,
                        addr: dummy_addr(learner_id),
                    },
                    now_ms,
                    &mut eff,
                )
                .expect("propose_conf_change on leader");
            node2.tick(now_ms, &mut eff);

            let rpcs = drain_local_effects(&mut node2, eff, now_ms);
            let mut to_node1 = Vec::new();
            pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut to_node1);

            if to_node1
                .iter()
                .any(|rpc| matches!(rpc, RaftRpc::AppendEntries { .. }))
            {
                retry_times_to_node1.push(now_ms - start_ms);
            }
        }

        let expected: Vec<u64> = (1..=6).map(|i| i * heartbeat_ms).collect();
        assert_eq!(
            retry_times_to_node1, expected,
            "continuous propose_conf_change must not starve heartbeat retries to probe-mode peer 1"
        );
    }

    #[test]
    fn chunked_install_snapshot_clean_catch_up() {
        let heartbeat_ms = 50;
        let (mut node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);
        node2.cfg.snapshot_chunk_bytes = 1024;

        let mut now_ms = start_ms + 10;
        let mut eff = Vec::new();
        node2
            .propose_batch(vec![b"e1".to_vec(), b"e2".to_vec()], None, now_ms, &mut eff)
            .expect("propose");
        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut dropped = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

        // Compact a 10 KiB + 37 byte snapshot (11 chunks at 1 KiB/chunk).
        let snap_payload: Vec<u8> = (0..(10 * 1024 + 37)).map(|i| (i % 251) as u8).collect();
        let compact_idx = node2.applied_index();
        let mut compact_eff = Vec::new();
        assert!(
            node2
                .compact(compact_idx, snap_payload.clone(), &mut compact_eff)
                .expect("compact")
        );
        let _ = drain_local_effects(&mut node2, compact_eff, now_ms);

        // Append a post-compaction tail entry so follower catches up on BOTH snapshot and tail.
        now_ms += 10;
        let mut tail_eff = Vec::new();
        node2
            .propose_batch(
                vec![b"tail-after-snap".to_vec()],
                None,
                now_ms,
                &mut tail_eff,
            )
            .expect("propose tail");
        let tail_rpcs = drain_local_effects(&mut node2, tail_eff, now_ms);
        pump_leader_and_node3(&mut node2, &mut node3, tail_rpcs, now_ms, &mut dropped);

        // Trigger snapshot streaming to lagging node 1.
        node2.peers.get_mut(&1).unwrap().next_index = 1;
        now_ms = start_ms + heartbeat_ms;
        let mut tick_eff = Vec::new();
        node2.tick(now_ms, &mut tick_eff);

        let mut in_flight: VecDeque<(NodeId, RaftRpc)> =
            drain_local_effects(&mut node2, tick_eff, now_ms).into();
        let mut chunk_count = 0usize;
        let mut installed_snapshots = Vec::new();
        while let Some((to, rpc)) = in_flight.pop_front() {
            if to == 1 && matches!(rpc, RaftRpc::InstallSnapshot { .. }) {
                chunk_count += 1;
            }
            let target = match to {
                1 => &mut node1,
                2 => &mut node2,
                3 => &mut node3,
                _ => continue,
            };
            let mut step_eff = Vec::new();
            target.handle_rpc(rpc, now_ms, &mut step_eff);
            for e in &step_eff {
                if let RaftEffect::InstallLocalSnapshot(s) = e {
                    installed_snapshots.push(s.clone());
                }
            }
            in_flight.extend(drain_local_effects(target, step_eff, now_ms));
        }

        assert_eq!(
            chunk_count, 11,
            "expected 11 chunks for 10277 B @ 1024 B/chunk"
        );
        assert_eq!(
            installed_snapshots.len(),
            1,
            "follower must install snapshot exactly once on done=true"
        );
        assert_eq!(
            installed_snapshots[0].data.as_ref(),
            snap_payload.as_slice()
        );
        assert_eq!(node1.snapshot_index(), compact_idx);
        assert_eq!(node1.last_log_index(), node2.last_log_index());
        assert_eq!(node1.commit_index(), node2.commit_index());
    }

    #[test]
    fn chunked_install_snapshot_recovers_from_dropped_duplicate_and_out_of_order_chunks() {
        let heartbeat_ms = 50;
        let election_min_ms = 150;
        let (mut node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, election_min_ms, 300, false);
        node2.cfg.snapshot_chunk_bytes = 1024;

        let mut now_ms = start_ms + 10;
        let mut eff = Vec::new();
        node2
            .propose_batch(vec![b"x".to_vec(), b"y".to_vec()], None, now_ms, &mut eff)
            .expect("propose");
        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut dropped = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

        let snap_payload: Vec<u8> = (0..(5 * 1024)).map(|i| ((i * 7) % 256) as u8).collect();
        let compact_idx = node2.applied_index();
        let mut compact_eff = Vec::new();
        assert!(
            node2
                .compact(compact_idx, snap_payload.clone(), &mut compact_eff)
                .expect("compact")
        );
        let _ = drain_local_effects(&mut node2, compact_eff, now_ms);

        node2.peers.get_mut(&1).unwrap().next_index = 1;
        now_ms = start_ms + heartbeat_ms;
        let mut tick_eff = Vec::new();
        node2.tick(now_ms, &mut tick_eff);
        let first_rpcs = drain_local_effects(&mut node2, tick_eff, now_ms);

        // Extract chunk 0 (offset=0) and deliver it to node 1.
        let chunk0 = first_rpcs
            .iter()
            .find(|(to, rpc)| *to == 1 && matches!(rpc, RaftRpc::InstallSnapshot { .. }))
            .expect("chunk 0")
            .1
            .clone();
        let mut n1_eff = Vec::new();
        node1.handle_rpc(chunk0.clone(), now_ms, &mut n1_eff);
        let resp0 = drain_local_effects(&mut node1, n1_eff, now_ms);
        assert!(matches!(
            resp0.as_slice(),
            [(
                2,
                RaftRpc::InstallSnapshotResp {
                    success: true,
                    match_index: 0,
                    next_offset: 1024,
                    ..
                }
            )]
        ));

        // 1) Inject a duplicate of chunk 0 -> follower must reply with next_offset=1024 without duplicating data.
        let mut dup_eff = Vec::new();
        node1.handle_rpc(chunk0.clone(), now_ms, &mut dup_eff);
        let dup_resp = drain_local_effects(&mut node1, dup_eff, now_ms);
        assert!(matches!(
            dup_resp.as_slice(),
            [(
                2,
                RaftRpc::InstallSnapshotResp {
                    success: true,
                    match_index: 0,
                    next_offset: 1024,
                    ..
                }
            )]
        ));

        // 2) Inject an out-of-order chunk (offset=3072) -> follower must reply with next_offset=1024.
        let ooo_chunk = RaftRpc::InstallSnapshot {
            term: node2.current_term(),
            leader_id: 2,
            last_included_index: compact_idx,
            last_included_term: node2.snapshot_term(),
            config: node2.snapshot_config().clone(),
            offset: 3072,
            done: false,
            data: snap_payload[3072..4096].to_vec(),
        };
        let mut ooo_eff = Vec::new();
        node1.handle_rpc(ooo_chunk, now_ms, &mut ooo_eff);
        let ooo_resp = drain_local_effects(&mut node1, ooo_eff, now_ms);
        assert!(matches!(
            ooo_resp.as_slice(),
            [(
                2,
                RaftRpc::InstallSnapshotResp {
                    success: true,
                    match_index: 0,
                    next_offset: 1024,
                    ..
                }
            )]
        ));

        // 3) Deliver resp0 to leader -> leader sends chunk 1 (offset=1024), which we DROP!
        let mut l_eff = Vec::new();
        node2.handle_rpc(resp0[0].1.clone(), now_ms, &mut l_eff);
        let dropped_chunk1 = drain_local_effects(&mut node2, l_eff, now_ms);
        assert!(dropped_chunk1.iter().any(|(to, rpc)| {
            *to == 1
                && matches!(
                    rpc,
                    RaftRpc::InstallSnapshot {
                        offset: 1024,
                        done: false,
                        ..
                    }
                )
        }));
        assert!(node2.peers[&1].snapshot_in_flight);

        // 4) Advance time past pipeline_rewind_ms so leader retries from offset 1024, then pump to completion.
        now_ms += 250;
        let mut retry_eff = Vec::new();
        node2.tick(now_ms, &mut retry_eff);
        let mut in_flight: VecDeque<(NodeId, RaftRpc)> =
            drain_local_effects(&mut node2, retry_eff, now_ms).into();
        while let Some((to, rpc)) = in_flight.pop_front() {
            let target = match to {
                1 => &mut node1,
                2 => &mut node2,
                3 => &mut node3,
                _ => continue,
            };
            let mut step_eff = Vec::new();
            target.handle_rpc(rpc, now_ms, &mut step_eff);
            in_flight.extend(drain_local_effects(target, step_eff, now_ms));
        }

        assert_eq!(node1.snapshot_index(), compact_idx);
        assert_eq!(
            node1.snapshot_data.as_deref(),
            Some(snap_payload.as_slice()),
            "reassembled snapshot must be byte-exact after drop, dup, and out-of-order chunks"
        );
    }

    #[test]
    fn chunked_install_snapshot_superseding_compaction_resets_partial_buffer() {
        let heartbeat_ms = 50;
        let (mut node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);
        node2.cfg.snapshot_chunk_bytes = 1024;

        let mut now_ms = start_ms + 10;
        let mut eff = Vec::new();
        node2
            .propose_batch(vec![b"a".to_vec()], None, now_ms, &mut eff)
            .expect("propose");
        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut dropped = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

        // First compaction at idx1.
        let snap1: Vec<u8> = vec![0x11; 4096];
        let idx1 = node2.applied_index();
        let mut c1_eff = Vec::new();
        assert!(node2.compact(idx1, snap1, &mut c1_eff).expect("compact 1"));
        let _ = drain_local_effects(&mut node2, c1_eff, now_ms);

        // Deliver chunk 0 of snap1 to node 1, then deliver its ACK back to leader (sending chunk 1).
        node2.peers.get_mut(&1).unwrap().next_index = 1;
        now_ms = start_ms + heartbeat_ms;
        let mut t1 = Vec::new();
        node2.tick(now_ms, &mut t1);
        let r1 = drain_local_effects(&mut node2, t1, now_ms);
        let chunk0_s1 = r1
            .iter()
            .find(|(to, rpc)| *to == 1 && matches!(rpc, RaftRpc::InstallSnapshot { .. }))
            .expect("chunk 0 snap1")
            .1
            .clone();
        let mut n1_eff = Vec::new();
        node1.handle_rpc(chunk0_s1, now_ms, &mut n1_eff);
        let ack0_s1 = drain_local_effects(&mut node1, n1_eff, now_ms);
        assert!(node1.pending_snapshot.is_some());

        // Before completing snap1, leader commits another entry and compacts to idx2 > idx1 with snap2!
        now_ms += 10;
        let mut p2 = Vec::new();
        node2
            .propose_batch(vec![b"b".to_vec()], None, now_ms, &mut p2)
            .expect("propose 2");
        let p2_rpcs = drain_local_effects(&mut node2, p2, now_ms);
        pump_leader_and_node3(&mut node2, &mut node3, p2_rpcs, now_ms, &mut dropped);

        let snap2: Vec<u8> = (0..5000).map(|i| (0xA0 ^ (i % 64)) as u8).collect();
        let idx2 = node2.applied_index();
        assert!(idx2 > idx1);
        let mut c2_eff = Vec::new();
        assert!(
            node2
                .compact(idx2, snap2.clone(), &mut c2_eff)
                .expect("compact 2")
        );
        let _ = drain_local_effects(&mut node2, c2_eff, now_ms);

        // Now deliver the stale ACK for snap1 chunk 0 to leader -> leader must reset to snap2 offset 0
        // and stream snap2 to completion, cleanly replacing node1's partial buffer for snap1.
        let mut in_flight: VecDeque<(NodeId, RaftRpc)> = ack0_s1.into();
        while let Some((to, rpc)) = in_flight.pop_front() {
            let target = match to {
                1 => &mut node1,
                2 => &mut node2,
                3 => &mut node3,
                _ => continue,
            };
            let mut step_eff = Vec::new();
            target.handle_rpc(rpc, now_ms, &mut step_eff);
            in_flight.extend(drain_local_effects(target, step_eff, now_ms));
        }

        assert_eq!(node1.snapshot_index(), idx2);
        assert!(node1.pending_snapshot.is_none());
        assert_eq!(
            node1.snapshot_data.as_deref(),
            Some(snap2.as_slice()),
            "superseding compaction must cleanly replace partial buffer with snap2"
        );
    }

    #[test]
    fn persisted_snapshot_index_waits_for_on_persisted_on_compact_and_install_snapshot() {
        let cluster = ClusterConfig::voters_only(vec![
            (1, dummy_addr(1)),
            (2, dummy_addr(2)),
            (3, dummy_addr(3)),
        ]);

        // Recovered snapshot starts already durable.
        let recovered_core = RaftCore::new(
            test_config(1, 50, 150, 300, false),
            cluster.clone(),
            RecoveredState {
                hard_state: HardState {
                    term: LeaderTerm(2),
                    voted_for: None,
                },
                snapshot: Some(Snapshot {
                    last_included_index: 7,
                    last_included_term: LeaderTerm(2),
                    config: cluster.clone(),
                    data: Arc::from(b"recovered".as_slice()),
                }),
                entries: Vec::new(),
            },
            0,
        );
        assert_eq!(recovered_core.snapshot_index(), 7);
        assert_eq!(recovered_core.persisted_snapshot_index(), 7);

        let heartbeat_ms = 50;
        let (mut node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(heartbeat_ms, 150, 300, false);

        let now_ms = start_ms + 10;
        let mut eff = Vec::new();
        node2
            .propose_batch(vec![b"k1".to_vec(), b"k2".to_vec()], None, now_ms, &mut eff)
            .expect("propose");
        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut dropped = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped);

        // 1. Local compact(): snapshot_index advances immediately, persisted_snapshot_index waits.
        let compact_idx = node2.applied_index();
        assert!(compact_idx > 0);
        assert_eq!(node2.persisted_snapshot_index(), 0);
        let mut compact_eff = Vec::new();
        assert!(
            node2
                .compact(compact_idx, b"snap-v1".to_vec(), &mut compact_eff)
                .expect("compact")
        );
        assert_eq!(node2.snapshot_index(), compact_idx);
        assert_eq!(
            node2.persisted_snapshot_index(),
            0,
            "persisted_snapshot_index must not advance before on_persisted"
        );
        let compact_pid = compact_eff
            .iter()
            .find_map(|e| match e {
                RaftEffect::Persist(req) if req.snapshot.is_some() => Some(req.persist_id),
                _ => None,
            })
            .expect("compact must emit snapshot Persist");
        assert_eq!(
            node2.in_flight_snapshot_persist(compact_idx),
            Some(compact_pid)
        );
        assert_eq!(node2.in_flight_snapshot_persist(compact_idx + 1), None);
        let mut ack_eff = Vec::new();
        node2.on_persisted(
            PersistAck {
                persist_id: compact_pid,
            },
            now_ms,
            &mut ack_eff,
        );
        assert_eq!(node2.persisted_snapshot_index(), compact_idx);
        assert_eq!(node2.in_flight_snapshot_persist(compact_idx), None);

        // 2. Follower on_install_snapshot(): persisted_snapshot_index waits for snapshot persist_id
        //    even if an earlier non-snapshot persist is still in flight.
        let mut pre_eff = Vec::new();
        node1.handle_rpc(
            RaftRpc::RequestVote {
                term: node2.current_term(),
                candidate_id: 2,
                last_log_index: compact_idx,
                last_log_term: node2.current_term(),
                force: false,
            },
            now_ms,
            &mut pre_eff,
        );
        let earlier_pid = pre_eff
            .iter()
            .find_map(|e| match e {
                RaftEffect::Persist(req) => Some(req.persist_id),
                _ => None,
            })
            .expect("RequestVote must emit HardState Persist");

        let mut install_eff = Vec::new();
        node1.handle_rpc(
            RaftRpc::InstallSnapshot {
                term: node2.current_term(),
                leader_id: 2,
                last_included_index: compact_idx,
                last_included_term: node2.snapshot_term(),
                config: cluster,
                offset: 0,
                done: true,
                data: b"snap-v1".to_vec(),
            },
            now_ms,
            &mut install_eff,
        );
        assert_eq!(node1.snapshot_index(), compact_idx);
        assert_eq!(
            node1.persisted_snapshot_index(),
            0,
            "follower persisted_snapshot_index must stay 0 before snapshot on_persisted"
        );

        // Acknowledging the earlier non-snapshot persist must not advance persisted_snapshot_index.
        let mut n1_ack1 = Vec::new();
        node1.on_persisted(
            PersistAck {
                persist_id: earlier_pid,
            },
            now_ms,
            &mut n1_ack1,
        );
        assert_eq!(node1.persisted_snapshot_index(), 0);

        let install_pid = install_eff
            .iter()
            .find_map(|e| match e {
                RaftEffect::Persist(req) if req.snapshot.is_some() => Some(req.persist_id),
                _ => None,
            })
            .expect("InstallSnapshot must emit snapshot Persist");
        assert!(install_pid > earlier_pid);
        assert_eq!(
            node1.in_flight_snapshot_persist(compact_idx),
            Some(install_pid)
        );
        let mut n1_ack2 = Vec::new();
        node1.on_persisted(
            PersistAck {
                persist_id: install_pid,
            },
            now_ms,
            &mut n1_ack2,
        );
        assert_eq!(node1.persisted_snapshot_index(), compact_idx);
    }

    fn pump_all_three(
        node1: &mut RaftCore,
        node2: &mut RaftCore,
        node3: &mut RaftCore,
        initial_rpcs: Vec<(NodeId, RaftRpc)>,
        now_ms: u64,
    ) {
        let mut in_flight: VecDeque<(NodeId, RaftRpc)> = initial_rpcs.into();
        while let Some((to, rpc)) = in_flight.pop_front() {
            let target = match to {
                1 => &mut *node1,
                2 => &mut *node2,
                3 => &mut *node3,
                _ => continue,
            };
            let mut eff = Vec::new();
            target.handle_rpc(rpc, now_ms, &mut eff);
            in_flight.extend(drain_local_effects(target, eff, now_ms));
        }
    }

    #[test]
    fn stopped_leader_auto_transfers_to_caught_up_healthy_voter() {
        let (_node1, mut node2, mut node3, now_ms) =
            elect_node2_with_node1_dropped(25, 100, 200, false);

        // Node 3 has already replied healthy (`stopped: false`) and is caught up.
        let mut eff = Vec::new();
        node2.on_state_machine_stopped(node2.last_log_index() + 1, now_ms, &mut eff);

        assert_eq!(node2.lead_transferee(), Some(3));
        assert!(
            eff.iter().any(|e| matches!(
                e,
                RaftEffect::SendRpc {
                    to: 3,
                    rpc: RaftRpc::TimeoutNow { .. }
                }
            )),
            "stopped leader must immediately emit TimeoutNow to caught-up healthy voter 3"
        );

        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        let mut dropped_for_1 = Vec::new();
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut dropped_for_1);

        assert_eq!(node3.role(), Role::Leader);
        assert_eq!(node2.role(), Role::Follower);
        assert!(node3.current_term() > LeaderTerm(1));

        // New healthy leader can commit and apply a new proposal.
        let mut prop_eff = Vec::new();
        let assigned = node3
            .propose_batch(
                vec![b"after-transfer".to_vec()],
                None,
                now_ms,
                &mut prop_eff,
            )
            .expect("new healthy leader must accept proposals");
        let prop_rpcs = drain_local_effects(&mut node3, prop_eff, now_ms);
        pump_leader_and_node3(
            &mut node2,
            &mut node3,
            prop_rpcs,
            now_ms,
            &mut dropped_for_1,
        );
        assert!(node3.applied_index() >= assigned[0].0);
    }

    #[test]
    fn stopped_leader_replicates_lagging_healthy_voter_then_transfers() {
        let (mut node1, mut node2, mut node3, start_ms) =
            elect_node2_with_node1_dropped(25, 100, 200, false);
        let mut now_ms = start_ms + 10;

        // Commit two entries on node 2 + node 3 while node 1 is lagging behind.
        let mut eff = Vec::new();
        node2
            .propose_batch(vec![b"e1".to_vec(), b"e2".to_vec()], None, now_ms, &mut eff)
            .unwrap();
        let rpcs = drain_local_effects(&mut node2, eff, now_ms);
        pump_leader_and_node3(&mut node2, &mut node3, rpcs, now_ms, &mut Vec::new());

        // Mark node 3 as stopped and node 1 as healthy-but-lagging (match_index = 0).
        let term = node2.current_term();
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term,
                from: 3,
                success: true,
                match_index: node2.last_log_index(),
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: node2.read_ctx_seq,
                stopped: true,
            },
            now_ms,
            &mut Vec::new(),
        );
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term,
                from: 1,
                success: false,
                match_index: 0,
                conflict_term: LeaderTerm(0),
                conflict_index: 1,
                read_ctx: node2.read_ctx_seq,
                stopped: false,
            },
            now_ms,
            &mut Vec::new(),
        );
        // Clear inflight on node 1 to simulate idle lagging peer before leader stops.
        node2.peers.get_mut(&1).unwrap().inflight_rpcs = 0;

        now_ms += 10;
        let mut stop_eff = Vec::new();
        node2.on_state_machine_stopped(node2.last_log_index(), now_ms, &mut stop_eff);
        assert_eq!(node2.lead_transferee(), Some(1));
        assert!(
            !stop_eff.iter().any(|e| matches!(
                e,
                RaftEffect::SendRpc {
                    rpc: RaftRpc::TimeoutNow { .. },
                    ..
                }
            )),
            "must not emit TimeoutNow before lagging voter 1 catches up"
        );
        assert!(
            stop_eff.iter().any(|e| matches!(
                e,
                RaftEffect::SendRpc {
                    to: 1,
                    rpc: RaftRpc::AppendEntries { .. }
                }
            )),
            "must replicate missing entries to lagging healthy voter 1"
        );

        let rpcs = drain_local_effects(&mut node2, stop_eff, now_ms);
        pump_all_three(&mut node1, &mut node2, &mut node3, rpcs, now_ms);

        assert_eq!(node1.role(), Role::Leader);
        assert_eq!(node2.role(), Role::Follower);
        assert!(
            node1.commit_index() >= node2.commit_index(),
            "new leader must have committed at least all entries from the old leader"
        );
    }

    #[test]
    fn stopped_follower_winning_election_waits_for_healthy_reply_then_transfers() {
        let cluster = ClusterConfig::voters_only(vec![
            (1, dummy_addr(1)),
            (2, dummy_addr(2)),
            (3, dummy_addr(3)),
        ]);
        let mut node2 = RaftCore::new(
            test_config(2, 25, 100, 200, false),
            cluster.clone(),
            RecoveredState::default(),
            0,
        );
        let mut node3 = RaftCore::new(
            test_config(3, 25, 100, 200, false),
            cluster,
            RecoveredState::default(),
            0,
        );
        // Node 2 is already stopped before winning the election.
        node2.stopped_at = Some(1);

        let elect_ms = node2.next_deadline_ms().max(100);
        let mut eff = Vec::new();
        node2.tick(elect_ms, &mut eff);
        let rpcs = drain_local_effects(&mut node2, eff, elect_ms);

        // Drive ONLY the vote phase (PreVote + RequestVote) without delivering AppendEntriesResp.
        let mut in_flight: VecDeque<(NodeId, RaftRpc)> = rpcs.into();
        let mut held_appends = Vec::new();
        while let Some((to, rpc)) = in_flight.pop_front() {
            match (to, &rpc) {
                (3, RaftRpc::AppendEntries { .. }) => {
                    held_appends.push(rpc);
                }
                (3, _) => {
                    let mut e = Vec::new();
                    node3.handle_rpc(rpc, elect_ms, &mut e);
                    in_flight.extend(drain_local_effects(&mut node3, e, elect_ms));
                }
                (2, _) => {
                    let mut e = Vec::new();
                    node2.handle_rpc(rpc, elect_ms, &mut e);
                    in_flight.extend(drain_local_effects(&mut node2, e, elect_ms));
                }
                _ => {}
            }
        }

        assert_eq!(node2.role(), Role::Leader);
        assert_eq!(
            node2.lead_transferee(),
            None,
            "newly elected stopped leader must not transfer before hearing a healthy reply"
        );
        assert!(!held_appends.is_empty());

        // A stopped reply from voter 1 must NOT trigger transfer.
        let mut s_eff = Vec::new();
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term: node2.current_term(),
                from: 1,
                success: true,
                match_index: node2.last_log_index(),
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: node2.read_ctx_seq,
                stopped: true,
            },
            elect_ms,
            &mut s_eff,
        );
        assert_eq!(node2.lead_transferee(), None);
        assert!(!s_eff.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                rpc: RaftRpc::TimeoutNow { .. },
                ..
            }
        )));

        // Deliver the held AppendEntries to healthy node 3 and pump -> node 3 replies healthy
        // and node 2 immediately transfers leadership to node 3.
        let initial: Vec<(NodeId, RaftRpc)> = held_appends.into_iter().map(|r| (3, r)).collect();
        pump_leader_and_node3(&mut node2, &mut node3, initial, elect_ms, &mut Vec::new());
        assert_eq!(node3.role(), Role::Leader);
        assert_eq!(node2.role(), Role::Follower);
    }

    #[test]
    fn stopped_leader_all_voters_stopped_or_unreachable_does_not_ping_pong() {
        let (_node1, mut node2, _node3, start_ms) =
            elect_node2_with_node1_dropped(25, 100, 200, false);
        let term = node2.current_term();

        // Voter 3 reports stopped; voter 1 is unreachable (never replies).
        node2.handle_rpc(
            RaftRpc::AppendEntriesResp {
                term,
                from: 3,
                success: true,
                match_index: node2.last_log_index(),
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: node2.read_ctx_seq,
                stopped: true,
            },
            start_ms,
            &mut Vec::new(),
        );

        let mut stop_eff = Vec::new();
        node2.on_state_machine_stopped(1, start_ms, &mut stop_eff);
        assert_eq!(node2.lead_transferee(), None);
        assert!(!stop_eff.iter().any(|e| matches!(
            e,
            RaftEffect::SendRpc {
                rpc: RaftRpc::TimeoutNow { .. },
                ..
            }
        )));

        // Advance across several heartbeat and election intervals with voter 3 still replying stopped.
        let mut now_ms = start_ms;
        for _ in 0..10 {
            now_ms += 25;
            let mut tick_eff = Vec::new();
            node2.tick(now_ms, &mut tick_eff);
            assert!(
                !tick_eff.iter().any(|e| matches!(
                    e,
                    RaftEffect::SendRpc {
                        rpc: RaftRpc::TimeoutNow { .. },
                        ..
                    }
                )),
                "must never send TimeoutNow when no healthy voter exists"
            );
            node2.handle_rpc(
                RaftRpc::AppendEntriesResp {
                    term,
                    from: 3,
                    success: true,
                    match_index: node2.last_log_index(),
                    conflict_term: LeaderTerm(0),
                    conflict_index: 0,
                    read_ctx: node2.read_ctx_seq,
                    stopped: true,
                },
                now_ms,
                &mut Vec::new(),
            );
        }
        assert_eq!(node2.role(), Role::Leader);
        assert_eq!(node2.current_term(), term);
        assert_eq!(node2.lead_transferee(), None);
    }

    #[test]
    fn stopped_leader_auto_transfer_fallback_on_target_stopped_and_timeout() {
        // Subcase A: chosen auto-transfer target reports stopped -> falls back to other healthy voter.
        {
            let (_node1, mut node2, _node3, start_ms) =
                elect_node2_with_node1_dropped(25, 100, 200, false);
            let term = node2.current_term();
            // Both node 1 and node 3 prove healthy in current term; node 3 has higher match_index.
            node2.handle_rpc(
                RaftRpc::AppendEntriesResp {
                    term,
                    from: 1,
                    success: true,
                    match_index: 0,
                    conflict_term: LeaderTerm(0),
                    conflict_index: 0,
                    read_ctx: node2.read_ctx_seq,
                    stopped: false,
                },
                start_ms,
                &mut Vec::new(),
            );
            let mut stop_eff = Vec::new();
            node2.on_state_machine_stopped(1, start_ms, &mut stop_eff);
            assert_eq!(node2.lead_transferee(), Some(3));

            // Node 3 now reports stopped -> must abort transfer to 3 and switch to 1.
            let mut resp_eff = Vec::new();
            node2.handle_rpc(
                RaftRpc::AppendEntriesResp {
                    term,
                    from: 3,
                    success: true,
                    match_index: node2.last_log_index(),
                    conflict_term: LeaderTerm(0),
                    conflict_index: 0,
                    read_ctx: node2.read_ctx_seq,
                    stopped: true,
                },
                start_ms + 10,
                &mut resp_eff,
            );
            assert_eq!(node2.lead_transferee(), Some(1));
        }

        // Subcase B: chosen target times out -> falls back to other healthy voter, then stops
        // after exhausting all voters in this term (no infinite TimeoutNow loop).
        {
            let (_node1, mut node2, _node3, start_ms) =
                elect_node2_with_node1_dropped(25, 100, 200, false);
            let term = node2.current_term();
            node2.handle_rpc(
                RaftRpc::AppendEntriesResp {
                    term,
                    from: 1,
                    success: true,
                    match_index: node2.last_log_index(),
                    conflict_term: LeaderTerm(0),
                    conflict_index: 0,
                    read_ctx: node2.read_ctx_seq,
                    stopped: false,
                },
                start_ms,
                &mut Vec::new(),
            );

            // Equal match_index -> tie-break picks smaller voter ID (node 1).
            let mut stop_eff = Vec::new();
            node2.on_state_machine_stopped(1, start_ms, &mut stop_eff);
            assert_eq!(node2.lead_transferee(), Some(1));

            // Advance past election_timeout_max_ms (200 ms) without node 1 taking over.
            let t1 = start_ms + 200;
            let mut tick1 = Vec::new();
            node2.tick(t1, &mut tick1);
            assert_eq!(
                node2.lead_transferee(),
                Some(3),
                "timeout on voter 1 must fall back to proven-healthy voter 3"
            );
            assert!(tick1.iter().any(|e| matches!(
                e,
                RaftEffect::SendRpc {
                    to: 3,
                    rpc: RaftRpc::TimeoutNow { .. }
                }
            )));

            // Keep quorum alive so check_quorum does not step down, and advance past voter 3's timeout.
            node2.peers.get_mut(&3).unwrap().last_ack_ms = t1 + 100;
            let t2 = t1 + 200;
            let mut tick2 = Vec::new();
            node2.tick(t2, &mut tick2);
            assert_eq!(
                node2.lead_transferee(),
                None,
                "after every healthy voter has been tried in this term, auto-transfer must stop"
            );
            assert!(!tick2.iter().any(|e| matches!(
                e,
                RaftEffect::SendRpc {
                    rpc: RaftRpc::TimeoutNow { .. },
                    ..
                }
            )));

            // Subsequent ticks must emit zero TimeoutNow RPCs in the same term.
            let mut tick3 = Vec::new();
            node2.tick(t2 + 50, &mut tick3);
            assert_eq!(node2.lead_transferee(), None);
            assert!(!tick3.iter().any(|e| matches!(
                e,
                RaftEffect::SendRpc {
                    rpc: RaftRpc::TimeoutNow { .. },
                    ..
                }
            )));
        }
    }

    #[test]
    fn stopped_follower_ignores_timeout_now() {
        let (_node1, _node2, mut node3, now_ms) =
            elect_node2_with_node1_dropped(25, 100, 200, false);
        node3.stopped_at = Some(1);
        let term = node3.current_term();

        for rpc_term in [term, LeaderTerm(term.0 + 1)] {
            let mut eff = Vec::new();
            node3.handle_rpc(
                RaftRpc::TimeoutNow {
                    term: rpc_term,
                    from: 2,
                },
                now_ms,
                &mut eff,
            );
            assert_eq!(node3.role(), Role::Follower);
            assert_eq!(node3.current_term(), term);
            assert!(eff.is_empty(), "stopped follower must ignore TimeoutNow");
        }
    }
}
