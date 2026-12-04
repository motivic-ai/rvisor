#![forbid(unsafe_code)]

//! Deterministic Simulation Testing (DST) for the pure sans-I/O `RaftCore`.
//!
//! Drives the EXACT production `RaftCore` across **10,000 distinct seeds**
//! spanning 3-to-5-node clusters, asymmetric network partitions, packet drops,
//! reordering, duplication, delayed/coalesced async WAL persistence, crashes
//! (including crashes before WAL durability completes), restarts, PreVote on/off,
//! linearizable `ReadIndex`, snapshot compaction + `InstallSnapshot`, and
//! mid-reconfig dynamic membership changes (`AddLearner`/`PromoteLearner`/`RemoveVoter`).
//!
//! Asserts ALL 5 Raft safety invariants on every step of every seed:
//! 1. Election Safety
//! 2. Leader Append-Only
//! 3. Log Matching
//! 4. Leader Completeness
//! 5. State Machine Safety
//!
//! Also verifies `ReadIndex` linearizability and post-heal liveness convergence!

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_log::raft::{
    ClusterConfig, ConfChange, EntryKind, HardState, LogEntry, NodeId, PersistAck, PersistRequest,
    RaftCore, RaftCoreConfig, RaftEffect, RaftError, RaftRpc, RaftWal, RecoveredState, Role,
    Snapshot, WalDurability,
};
use rvisor_protocol::LeaderTerm;

// --- Deterministic PRNG ---

#[derive(Clone)]
struct SimRng {
    state: u64,
}

impl SimRng {
    fn new(seed: u64) -> Self {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
        if s == 0 {
            s = 0xDEAD_BEEF_CAFE_BABE;
        }
        Self { state: s }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn range(&mut self, max_exclusive: u64) -> u64 {
        if max_exclusive <= 1 {
            return 0;
        }
        self.next_u64() % max_exclusive
    }

    fn chance_pct(&mut self, pct: u64) -> bool {
        pct > 0 && self.range(100) < pct
    }
}

// --- Simulated Deterministic State Machine ---

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SimSm {
    last_applied: u64,
    hash: u64,
    count: u64,
}

impl SimSm {
    fn apply(&mut self, index: u64, term: LeaderTerm, payload: &[u8]) {
        if index <= self.last_applied {
            return;
        }
        self.last_applied = index;
        self.count += 1;
        // Deterministic rolling mix over (index, term, payload).
        let mut h = self.hash ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ term.0;
        for &b in payload {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
        self.hash = h ^ (h >> 31);
    }

    fn encode_snapshot(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24);
        out.extend_from_slice(&self.last_applied.to_le_bytes());
        out.extend_from_slice(&self.hash.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out
    }

    fn decode_snapshot(bytes: &[u8]) -> Self {
        assert_eq!(bytes.len(), 24, "corrupt SimSm snapshot");
        Self {
            last_applied: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            hash: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            count: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        }
    }
}

// --- Simulated Durable WAL/Snapshot Disk ---

#[derive(Clone, Debug, Default)]
struct SimDisk {
    hard_state: HardState,
    snapshot: Option<Snapshot>,
    entries: Vec<LogEntry>,
    pending_wal: VecDeque<(u64, PersistRequest)>,
}

impl SimDisk {
    fn apply_persist(&mut self, req: &PersistRequest) {
        if let Some(snap) = &req.snapshot {
            if let Some(hs) = req.hard_state {
                self.hard_state = hs;
            }
            self.snapshot = Some(snap.clone());
            self.entries = req
                .snapshot_suffix
                .iter()
                .filter(|e| e.index > snap.last_included_index)
                .cloned()
                .collect();
            return;
        }
        if let Some(hs) = req.hard_state {
            self.hard_state = hs;
        }
        if let Some(keep) = req.truncate_after {
            self.entries.retain(|e| e.index <= keep);
        }
        let snap_idx = self.snapshot.as_ref().map_or(0, |s| s.last_included_index);
        for entry in &req.entries {
            if entry.index <= snap_idx {
                continue;
            }
            let expected = self.entries.last().map_or(snap_idx + 1, |e| e.index + 1);
            assert_eq!(
                entry.index, expected,
                "SimDisk non-contiguous persist entry: expected {expected}, got {}",
                entry.index
            );
            self.entries.push(entry.clone());
        }
    }

    fn recovered(&self) -> RecoveredState {
        RecoveredState {
            hard_state: self.hard_state,
            snapshot: self.snapshot.clone(),
            entries: self.entries.clone(),
        }
    }
}

struct SimNode {
    id: NodeId,
    core: Option<RaftCore>,
    sm: SimSm,
    disk: SimDisk,
    core_cfg: RaftCoreConfig,
    initial_config: ClusterConfig,
    /// This node's clock rate in parts per thousand of simulated real time, and the
    /// `(real, local)` instant it last changed at.
    clock_permille: u64,
    clock_base: (u64, u64),
}

struct InFlightRpc {
    deliver_at_ms: u64,
    from: NodeId,
    to: NodeId,
    rpc: RaftRpc,
}

#[derive(Clone, Copy)]
struct Scenario {
    node_count: usize,
    pre_vote: bool,
    check_quorum: bool,
    drop_pct: u64,
    dup_pct: u64,
    max_net_delay_ms: u64,
    max_wal_delay_ms: u64,
    enable_partitions: bool,
    enable_crashes: bool,
    enable_snapshots: bool,
    enable_reconfig: bool,
    enable_read_index: bool,
    chaos_steps: usize,
}

fn node_addr(id: NodeId) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 20_000 + id as u16)
}

type EntrySnapshot = (LeaderTerm, EntryKind, Vec<u8>);
type LeaderLogHistory = HashMap<(NodeId, LeaderTerm), BTreeMap<u64, EntrySnapshot>>;

struct Simulator {
    seed: u64,
    rng: SimRng,
    now_ms: u64,
    scenario: Scenario,
    nodes: BTreeMap<NodeId, SimNode>,
    blocked: HashMap<(NodeId, NodeId), bool>,
    net: Vec<InFlightRpc>,
    next_proposal_seq: u64,
    next_read_req_id: u64,
    next_extra_node_id: NodeId,
    reconfig_stage: u8,
    reconfig_cycles_done: u8,
    reconfig_new_node: Option<NodeId>,
    reconfig_victim: Option<NodeId>,

    // Safety oracle trackers
    leaders_by_term: HashMap<LeaderTerm, NodeId>,
    leader_logs: LeaderLogHistory,
    committed_truth: BTreeMap<u64, EntrySnapshot>,
    applied_truth: BTreeMap<u64, (LeaderTerm, Vec<u8>)>,
    snapshot_truth: BTreeMap<u64, Vec<u8>>,
    truth_sm: SimSm,
    truth_sm_index: u64,
    max_committed_index: u64,
    pending_read_min_index: HashMap<u64, u64>,
    completed_reads: u64,
    committed_normal_count: u64,
    leadership_lost: Vec<NodeId>,
    disk_stall_until: HashMap<NodeId, u64>,
    disk_stall_pct: u64,
    /// Hold the next `AppendEntriesResp` from `.0` to `.1` in the network `.2` ms longer.
    hold_reply: Option<(NodeId, NodeId, u64)>,
    held_replies: u64,
    durable_checked: u64,
}

impl Simulator {
    fn new(seed: u64, scenario: Scenario) -> Self {
        let mut rng = SimRng::new(seed);
        let initial_pairs: Vec<(NodeId, SocketAddr)> = (1..=scenario.node_count as u64)
            .map(|id| (id, node_addr(id)))
            .collect();
        let initial_config = ClusterConfig::voters_only(initial_pairs);

        let mut nodes = BTreeMap::new();
        for id in 1..=scenario.node_count as u64 {
            let mut core_cfg = RaftCoreConfig::new(id);
            core_cfg.pre_vote = scenario.pre_vote;
            core_cfg.check_quorum = scenario.check_quorum;
            core_cfg.heartbeat_interval_ms = 20;
            core_cfg.election_timeout_min_ms = 80;
            core_cfg.election_timeout_max_ms = 160;
            core_cfg.check_quorum_timeout_ms = 200;
            core_cfg.lease_reads = true;
            core_cfg.rng_seed = rng.next_u64() | 1;

            let core = RaftCore::new(
                core_cfg.clone(),
                initial_config.clone(),
                RecoveredState::default(),
                0,
            );
            nodes.insert(
                id,
                SimNode {
                    id,
                    core: Some(core),
                    sm: SimSm::default(),
                    disk: SimDisk::default(),
                    core_cfg,
                    initial_config: initial_config.clone(),
                    clock_permille: 1000,
                    clock_base: (0, 0),
                },
            );
        }

        let mut snapshot_truth = BTreeMap::new();
        snapshot_truth.insert(0, SimSm::default().encode_snapshot());

        Self {
            seed,
            rng,
            now_ms: 0,
            scenario,
            nodes,
            blocked: HashMap::new(),
            net: Vec::new(),
            next_proposal_seq: 1,
            next_read_req_id: 1,
            next_extra_node_id: scenario.node_count as u64 + 1,
            reconfig_stage: 0,
            reconfig_cycles_done: 0,
            reconfig_new_node: None,
            reconfig_victim: None,
            leaders_by_term: HashMap::new(),
            leader_logs: HashMap::new(),
            committed_truth: BTreeMap::new(),
            applied_truth: BTreeMap::new(),
            snapshot_truth,
            truth_sm: SimSm::default(),
            truth_sm_index: 0,
            max_committed_index: 0,
            pending_read_min_index: HashMap::new(),
            completed_reads: 0,
            committed_normal_count: 0,
            leadership_lost: Vec::new(),
            disk_stall_until: HashMap::new(),
            disk_stall_pct: 0,
            hold_reply: None,
            held_replies: 0,
            durable_checked: 0,
        }
    }

    fn step(&mut self) {
        self.step_ms(20);
    }

    fn step_ms(&mut self, ms: u64) {
        self.now_ms += ms;
        self.deliver_ready_wal();
        self.deliver_ready_net();
        self.tick_all();
        self.assert_invariants();
    }

    fn core(&self, id: NodeId) -> &RaftCore {
        self.nodes[&id].core.as_ref().expect("node is up")
    }

    fn run_until_leader(&mut self) -> NodeId {
        for _ in 0..100 {
            self.step();
            if let Some(&lid) = self.current_leaders().first()
                && self.core(lid).commit_index() >= self.core(lid).last_log_index()
            {
                return lid;
            }
        }
        panic!("seed {}: no leader elected", self.seed);
    }

    fn propose_on(&mut self, id: NodeId, payload: &[u8]) -> u64 {
        let mut effects = Vec::new();
        let now = self.local_ms(id);
        let assigned = self
            .nodes
            .get_mut(&id)
            .and_then(|n| n.core.as_mut())
            .expect("node is up")
            .propose_batch(vec![payload.to_vec()], None, now, &mut effects)
            .expect("propose on leader");
        self.process_effects(id, effects);
        assigned[0].0
    }

    fn block_both(&mut self, a: NodeId, b: NodeId) {
        self.blocked.insert((a, b), true);
        self.blocked.insert((b, a), true);
    }

    /// `id`'s own clock: every `RaftCore` call on a node uses it, so the margin meets drift.
    fn local_ms(&self, id: NodeId) -> u64 {
        self.nodes.get(&id).map_or(self.now_ms, |n| {
            n.clock_base.1 + (self.now_ms - n.clock_base.0) * n.clock_permille / 1000
        })
    }

    fn set_clock_rate(&mut self, id: NodeId, permille: u64) {
        let local = self.local_ms(id);
        let node = self.nodes.get_mut(&id).unwrap();
        node.clock_base = (self.now_ms, local);
        node.clock_permille = permille;
    }

    /// Give every node a clock rate within ±`max_off_permille` of real time.
    fn skew_clocks(&mut self, max_off_permille: u64) {
        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in ids {
            let rate = 1000 - max_off_permille + self.rng.range(2 * max_off_permille + 1);
            self.set_clock_rate(id, rate);
        }
    }

    fn stall_disk(&mut self, id: NodeId, for_ms: u64) {
        self.disk_stall_until.insert(id, self.now_ms + for_ms);
    }

    fn disk_stalled(&self, id: NodeId) -> bool {
        self.disk_stall_until
            .get(&id)
            .is_some_and(|&until| self.now_ms < until)
    }

    fn on_disk(&self, id: NodeId, index: u64, term: LeaderTerm) -> bool {
        let disk = &self.nodes[&id].disk;
        let first = disk.entries.first().map_or(u64::MAX, |e| e.index);
        disk.snapshot
            .as_ref()
            .is_some_and(|s| s.last_included_index >= index)
            || (index >= first
                && disk
                    .entries
                    .get((index - first) as usize)
                    .is_some_and(|e| e.term == term))
    }

    fn is_blocked(&self, from: NodeId, to: NodeId) -> bool {
        *self.blocked.get(&(from, to)).unwrap_or(&false)
    }

    fn process_effects(&mut self, from: NodeId, effects: Vec<RaftEffect>) {
        let mut queue = VecDeque::from(effects);
        while let Some(eff) = queue.pop_front() {
            match eff {
                RaftEffect::SendRpc { to, rpc } => {
                    self.enqueue_net(from, to, rpc);
                }
                RaftEffect::BroadcastRpc { targets, rpc } => {
                    for to in targets {
                        self.enqueue_net(from, to, rpc.clone());
                    }
                }
                RaftEffect::Persist(req) => {
                    let delay = if self.scenario.max_wal_delay_ms == 0 {
                        0
                    } else {
                        self.rng.range(self.scenario.max_wal_delay_ms + 1)
                    };
                    let queue_empty = self
                        .nodes
                        .get(&from)
                        .is_none_or(|n| n.disk.pending_wal.is_empty());
                    if delay == 0 && queue_empty && !self.disk_stalled(from) {
                        let pid = req.persist_id;
                        let now = self.local_ms(from);
                        let mut next_eff = Vec::new();
                        if let Some(node) = self.nodes.get_mut(&from) {
                            node.disk.apply_persist(&req);
                            if let Some(core) = node.core.as_mut() {
                                core.on_persisted(
                                    PersistAck { persist_id: pid },
                                    now,
                                    &mut next_eff,
                                );
                            }
                        }
                        queue.extend(next_eff);
                    } else if let Some(node) = self.nodes.get_mut(&from) {
                        let prev_due = node
                            .disk
                            .pending_wal
                            .back()
                            .map_or(self.now_ms, |&(due, _)| due);
                        let deliver_at = (self.now_ms + delay).max(prev_due);
                        node.disk.pending_wal.push_back((deliver_at, req));
                    }
                }
                RaftEffect::InstallLocalSnapshot(snap) => {
                    if let Some(expected) = self.snapshot_truth.get(&snap.last_included_index) {
                        assert_eq!(
                            snap.data.as_ref(),
                            expected.as_slice(),
                            "seed {}: State Machine Safety violation on InstallSnapshot at idx {}",
                            self.seed,
                            snap.last_included_index
                        );
                    }
                    if let Some(node) = self.nodes.get_mut(&from) {
                        node.sm = SimSm::decode_snapshot(&snap.data);
                        if let Some(core) = node.core.as_mut() {
                            let mut more = Vec::new();
                            core.on_applied(snap.last_included_index, &mut more);
                            queue.extend(more);
                        }
                    }
                }
                RaftEffect::ApplyCommitted {
                    up_to_index,
                    entries,
                } => {
                    for entry in entries {
                        self.record_committed_entry(&entry);
                        if entry.kind == EntryKind::Normal {
                            if let Some((exp_term, exp_payload)) =
                                self.applied_truth.get(&entry.index)
                            {
                                assert_eq!(
                                    (*exp_term, exp_payload.as_slice()),
                                    (entry.term, entry.payload.as_slice()),
                                    "seed {}: State Machine Safety violation at idx {}",
                                    self.seed,
                                    entry.index
                                );
                            } else {
                                self.applied_truth
                                    .insert(entry.index, (entry.term, entry.payload.clone()));
                                self.committed_normal_count += 1;
                            }
                            if let Some(node) = self.nodes.get_mut(&from) {
                                node.sm.apply(entry.index, entry.term, &entry.payload);
                            }
                        }
                        // Advance global truth SM monotonically so snapshot oracle stays exact.
                        self.advance_truth_sm(entry.index);
                    }
                    let mut next_eff = Vec::new();
                    if let Some(node) = self.nodes.get_mut(&from)
                        && let Some(core) = node.core.as_mut()
                    {
                        core.on_applied(up_to_index, &mut next_eff);
                    }
                    queue.extend(next_eff);
                }
                RaftEffect::CompleteReadIndex { req_id, result } => {
                    if let Some(min_required) = self.pending_read_min_index.remove(&req_id)
                        && let Ok(read_idx) = result
                    {
                        assert!(
                            read_idx >= min_required,
                            "seed {}: ReadIndex linearizability violation: got {read_idx} < required {min_required}",
                            self.seed
                        );
                        self.completed_reads += 1;
                    }
                }
                RaftEffect::ConfigChanged(_) => {}
                RaftEffect::LeadershipLost { .. } => self.leadership_lost.push(from),
            }
        }
    }

    fn record_committed_entry(&mut self, entry: &LogEntry) {
        if entry.index > self.max_committed_index {
            self.max_committed_index = entry.index;
        }
        if let Some((t, k, p)) = self.committed_truth.get(&entry.index) {
            assert_eq!(
                (*t, *k, p.as_slice()),
                (entry.term, entry.kind, entry.payload.as_slice()),
                "seed {}: committed log divergence at index {}",
                self.seed,
                entry.index
            );
        } else {
            self.committed_truth
                .insert(entry.index, (entry.term, entry.kind, entry.payload.clone()));
        }
    }

    fn advance_truth_sm(&mut self, up_to: u64) {
        while self.truth_sm_index < up_to {
            let next = self.truth_sm_index + 1;
            let Some((term, kind, payload)) = self.committed_truth.get(&next) else {
                break;
            };
            if *kind == EntryKind::Normal {
                self.truth_sm.apply(next, *term, payload);
            }
            self.truth_sm_index = next;
            self.snapshot_truth
                .insert(next, self.truth_sm.encode_snapshot());
        }
    }

    fn enqueue_net(&mut self, from: NodeId, to: NodeId, rpc: RaftRpc) {
        if self.is_blocked(from, to) {
            return;
        }
        if self.rng.chance_pct(self.scenario.drop_pct) {
            return;
        }
        let mut delay = 1 + self.rng.range(self.scenario.max_net_delay_ms.max(1));
        if let Some((hf, ht, extra)) = self.hold_reply
            && (hf, ht) == (from, to)
            && matches!(rpc, RaftRpc::AppendEntriesResp { .. })
        {
            delay += extra;
            self.hold_reply = None;
            self.held_replies += 1;
        }
        self.net.push(InFlightRpc {
            deliver_at_ms: self.now_ms + delay,
            from,
            to,
            rpc: rpc.clone(),
        });
        if self.rng.chance_pct(self.scenario.dup_pct) {
            let extra = 1 + self.rng.range(self.scenario.max_net_delay_ms.max(1) * 2);
            self.net.push(InFlightRpc {
                deliver_at_ms: self.now_ms + extra,
                from,
                to,
                rpc,
            });
        }
    }

    fn deliver_ready_wal(&mut self) {
        let node_ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in node_ids {
            if self.disk_stalled(id) {
                continue;
            }
            let mut last_pid: Option<u64> = None;
            let mut effects = Vec::new();
            let now = self.local_ms(id);
            if let Some(node) = self.nodes.get_mut(&id) {
                if node.core.is_none() {
                    continue;
                }
                while let Some((due, _)) = node.disk.pending_wal.front() {
                    if *due > self.now_ms {
                        break;
                    }
                    let (_, req) = node.disk.pending_wal.pop_front().unwrap();
                    last_pid = Some(req.persist_id);
                    node.disk.apply_persist(&req);
                }
                if let Some(pid) = last_pid
                    && let Some(core) = node.core.as_mut()
                {
                    core.on_persisted(PersistAck { persist_id: pid }, now, &mut effects);
                }
            }
            if !effects.is_empty() {
                self.process_effects(id, effects);
            }
        }
    }

    fn deliver_ready_net(&mut self) {
        let mut due = Vec::new();
        let mut later = Vec::with_capacity(self.net.len());
        for msg in self.net.drain(..) {
            if msg.deliver_at_ms <= self.now_ms {
                due.push(msg);
            } else {
                later.push(msg);
            }
        }
        self.net = later;

        // Deterministic Fisher-Yates shuffle of same-tick arrivals to stress reordering.
        let len = due.len();
        if len > 1 {
            for i in (1..len).rev() {
                let j = self.rng.range((i + 1) as u64) as usize;
                due.swap(i, j);
            }
        }

        for msg in due {
            if self.is_blocked(msg.from, msg.to) {
                continue;
            }
            let mut effects = Vec::new();
            let now = self.local_ms(msg.to);
            if let Some(node) = self.nodes.get_mut(&msg.to)
                && let Some(core) = node.core.as_mut()
            {
                core.handle_rpc(msg.rpc, now, &mut effects);
            }
            if !effects.is_empty() {
                self.process_effects(msg.to, effects);
            }
        }
    }

    fn tick_all(&mut self) {
        let node_ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in node_ids {
            let mut effects = Vec::new();
            let now = self.local_ms(id);
            if let Some(node) = self.nodes.get_mut(&id)
                && let Some(core) = node.core.as_mut()
            {
                core.tick(now, &mut effects);
            }
            if !effects.is_empty() {
                self.process_effects(id, effects);
            }
        }
    }

    fn current_leaders(&self) -> Vec<NodeId> {
        self.nodes
            .values()
            .filter_map(|n| n.core.as_ref().and_then(|c| c.is_leader().then_some(n.id)))
            .collect()
    }

    fn propose_on_any_leader(&mut self) -> Option<u64> {
        let leaders = self.current_leaders();
        if leaders.is_empty() {
            return None;
        }
        let target = leaders[self.rng.range(leaders.len() as u64) as usize];
        let seq = self.next_proposal_seq;
        self.next_proposal_seq += 1;
        let payload = seq.to_le_bytes().to_vec();
        let mut effects = Vec::new();
        let now = self.local_ms(target);
        let assigned = if let Some(node) = self.nodes.get_mut(&target)
            && let Some(core) = node.core.as_mut()
        {
            core.propose_batch(vec![payload], None, now, &mut effects)
                .ok()
                .and_then(|v| v.first().map(|&(idx, _)| idx))
        } else {
            None
        };
        if !effects.is_empty() {
            self.process_effects(target, effects);
        }
        assigned
    }

    fn issue_read_index_on_leader(&mut self, target: NodeId) -> u64 {
        let req_id = self.next_read_req_id;
        self.next_read_req_id += 1;
        // Record the highest index committed across the entire cluster right before this ReadIndex.
        self.pending_read_min_index
            .insert(req_id, self.max_committed_index);
        let mut effects = Vec::new();
        let now = self.local_ms(target);
        if let Some(node) = self.nodes.get_mut(&target)
            && let Some(core) = node.core.as_mut()
        {
            core.read_index(req_id, now, &mut effects);
        }
        if !effects.is_empty() {
            self.process_effects(target, effects);
        }
        req_id
    }

    fn crash_node(&mut self, id: NodeId) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.core = None;
            // Unpersisted WAL batches are LOST on hard crash!
            node.disk.pending_wal.clear();
        }
    }

    fn restart_node(&mut self, id: NodeId) {
        let now = self.local_ms(id);
        if let Some(node) = self.nodes.get_mut(&id) {
            if node.core.is_some() {
                return;
            }
            let recovered = node.disk.recovered();
            node.sm = match &recovered.snapshot {
                Some(snap) => SimSm::decode_snapshot(&snap.data),
                None => SimSm::default(),
            };
            let mut cfg = node.core_cfg.clone();
            cfg.rng_seed = self.rng.next_u64() | 1;
            node.core = Some(RaftCore::new(
                cfg,
                node.initial_config.clone(),
                recovered,
                now,
            ));
        }
    }

    fn maybe_inject_snapshot(&mut self) {
        let live: Vec<NodeId> = self
            .nodes
            .values()
            .filter_map(|n| n.core.as_ref().map(|_| n.id))
            .collect();
        if live.is_empty() {
            return;
        }
        let id = live[self.rng.range(live.len() as u64) as usize];
        let mut effects = Vec::new();
        if let Some(node) = self.nodes.get_mut(&id)
            && let Some(core) = node.core.as_mut()
        {
            let target = core.applied_index().min(core.persisted_index());
            if target > core.snapshot_index() && node.sm.last_applied <= target {
                // Only snapshot when `applied_index <= persisted_index` so `node.sm` matches exact `applied_index`.
                if core.applied_index() <= core.persisted_index() {
                    let exact_idx = core.applied_index();
                    let snap_bytes = node.sm.encode_snapshot();
                    let _ = core.compact(exact_idx, snap_bytes, &mut effects);
                }
            }
        }
        if !effects.is_empty() {
            self.process_effects(id, effects);
        }
    }

    fn maybe_step_reconfig(&mut self) {
        let leaders = self.current_leaders();
        if leaders.is_empty() {
            return;
        }
        let leader_id = leaders[0];
        let leader_now = self.local_ms(leader_id);
        let mut effects = Vec::new();
        match self.reconfig_stage {
            0 => {
                // Spawn a new node and propose AddLearner (only if no learner is still unpromoted).
                let leader_cfg = self.nodes[&leader_id]
                    .core
                    .as_ref()
                    .unwrap()
                    .config()
                    .clone();
                if !leader_cfg.learners.is_empty() {
                    if let Some(&existing_learner) = leader_cfg.learners.first() {
                        self.reconfig_new_node = Some(existing_learner);
                        self.reconfig_stage = 1;
                    }
                    return;
                }
                let new_id = self.next_extra_node_id;
                let mut learner_init = leader_cfg.clone();
                learner_init.learners.push(new_id);
                learner_init.addrs.push((new_id, node_addr(new_id)));

                let mut res = Err(());
                if let Some(leader) = self.nodes.get_mut(&leader_id)
                    && let Some(core) = leader.core.as_mut()
                    && core
                        .propose_conf_change(
                            ConfChange::AddLearner {
                                node_id: new_id,
                                addr: node_addr(new_id),
                            },
                            leader_now,
                            &mut effects,
                        )
                        .is_ok()
                {
                    res = Ok(());
                }
                if res.is_ok() {
                    self.next_extra_node_id += 1;
                    let mut core_cfg = RaftCoreConfig::new(new_id);
                    core_cfg.pre_vote = self.scenario.pre_vote;
                    core_cfg.check_quorum = self.scenario.check_quorum;
                    core_cfg.heartbeat_interval_ms = 20;
                    core_cfg.election_timeout_min_ms = 80;
                    core_cfg.election_timeout_max_ms = 160;
                    core_cfg.check_quorum_timeout_ms = 200;
                    core_cfg.lease_reads = true;
                    core_cfg.rng_seed = self.rng.next_u64() | 1;
                    let new_core = RaftCore::new(
                        core_cfg.clone(),
                        learner_init.clone(),
                        RecoveredState::default(),
                        self.now_ms,
                    );
                    self.nodes.insert(
                        new_id,
                        SimNode {
                            id: new_id,
                            core: Some(new_core),
                            sm: SimSm::default(),
                            disk: SimDisk::default(),
                            core_cfg,
                            initial_config: learner_init,
                            clock_permille: 1000,
                            clock_base: (self.now_ms, self.now_ms),
                        },
                    );
                    self.reconfig_new_node = Some(new_id);
                    self.reconfig_stage = 1;
                }
            }
            1 => {
                // Promote learner once it is a learner in leader's config and caught up (or ready).
                if let Some(new_id) = self.reconfig_new_node
                    && let Some(leader) = self.nodes.get_mut(&leader_id)
                    && let Some(core) = leader.core.as_mut()
                    && core.config().is_learner(new_id)
                    && core
                        .propose_conf_change(
                            ConfChange::PromoteLearner { node_id: new_id },
                            leader_now,
                            &mut effects,
                        )
                        .is_ok()
                {
                    self.reconfig_stage = 2;
                }
            }
            2 => {
                // Remove a voter (including sometimes removing the leader itself!).
                let candidate_victim = {
                    let core = self.nodes[&leader_id].core.as_ref().unwrap();
                    let voters = &core.config().voters;
                    if voters.len() > 3 {
                        let pick_self = self.rng.chance_pct(35);
                        if pick_self && voters.contains(&leader_id) {
                            Some(leader_id)
                        } else {
                            voters.iter().copied().find(|&v| v != leader_id)
                        }
                    } else {
                        None
                    }
                };
                if let Some(victim) = candidate_victim
                    && let Some(leader) = self.nodes.get_mut(&leader_id)
                    && let Some(core) = leader.core.as_mut()
                    && core
                        .propose_conf_change(
                            ConfChange::RemoveVoter { node_id: victim },
                            leader_now,
                            &mut effects,
                        )
                        .is_ok()
                {
                    self.reconfig_victim = Some(victim);
                    self.reconfig_cycles_done += 1;
                    // Run up to 3 consecutive AddLearner -> PromoteLearner -> RemoveVoter cycles!
                    if self.reconfig_cycles_done < 3 {
                        self.reconfig_stage = 0;
                        self.reconfig_new_node = None;
                    } else {
                        self.reconfig_stage = 3;
                    }
                }
            }
            _ => {}
        }
        if !effects.is_empty() {
            self.process_effects(leader_id, effects);
        }
    }

    fn inject_faults(&mut self) {
        let all_ids: Vec<NodeId> = self.nodes.keys().copied().collect();

        // Asymmetric partitions & heals.
        if self.scenario.enable_partitions && self.rng.chance_pct(15) {
            let mode = self.rng.range(4);
            match mode {
                0 => {
                    // Heal all partitions.
                    self.blocked.clear();
                }
                1 => {
                    // Isolate one random node symmetrically.
                    self.blocked.clear();
                    let target = all_ids[self.rng.range(all_ids.len() as u64) as usize];
                    for &other in &all_ids {
                        if other != target {
                            self.blocked.insert((target, other), true);
                            self.blocked.insert((other, target), true);
                        }
                    }
                }
                2 => {
                    // Asymmetric one-way block between two random nodes.
                    let a = all_ids[self.rng.range(all_ids.len() as u64) as usize];
                    let b = all_ids[self.rng.range(all_ids.len() as u64) as usize];
                    if a != b {
                        self.blocked.insert((a, b), true);
                    }
                }
                _ => {
                    // Split into two groups (minority vs majority).
                    self.blocked.clear();
                    let cut = (all_ids.len() / 2).max(1);
                    for &a in &all_ids[..cut] {
                        for &b in &all_ids[cut..] {
                            self.blocked.insert((a, b), true);
                            self.blocked.insert((b, a), true);
                        }
                    }
                }
            }
        }

        // Crashes and restarts.
        if self.scenario.enable_crashes && self.rng.chance_pct(12) {
            let target = all_ids[self.rng.range(all_ids.len() as u64) as usize];
            let is_up = self.nodes[&target].core.is_some();
            if is_up {
                // Keep at least 1 node alive during chaos.
                let up_count = self.nodes.values().filter(|n| n.core.is_some()).count();
                if up_count > 1 {
                    self.crash_node(target);
                }
            } else {
                self.restart_node(target);
            }
        }

        if self.rng.chance_pct(self.disk_stall_pct) {
            let target = all_ids[self.rng.range(all_ids.len() as u64) as usize];
            let for_ms = 100 + self.rng.range(700);
            self.stall_disk(target, for_ms);
        }

        // Periodic snapshots.
        if self.scenario.enable_snapshots && self.rng.chance_pct(18) {
            self.maybe_inject_snapshot();
        }

        // Dynamic membership reconfigurations.
        if self.scenario.enable_reconfig && self.rng.chance_pct(12) {
            self.maybe_step_reconfig();
        }

        // Client proposals.
        if self.rng.chance_pct(35) {
            let _ = self.propose_on_any_leader();
        }

        // Linearizable ReadIndex probes.
        if self.scenario.enable_read_index && self.rng.chance_pct(25) {
            let leaders = self.current_leaders();
            if !leaders.is_empty() {
                let target = leaders[self.rng.range(leaders.len() as u64) as usize];
                let _ = self.issue_read_index_on_leader(target);
            }
        }
    }

    /// Assert ALL 5 Raft safety invariants across every live node.
    fn assert_invariants(&mut self) {
        // First capture any newly committed entries directly from every live node's commit_index.
        let node_ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        let mut newly_committed = Vec::new();
        for &id in &node_ids {
            if let Some(core) = self.nodes[&id].core.as_ref() {
                let ci = core.commit_index();
                if ci > self.max_committed_index {
                    self.max_committed_index = ci;
                }
                let start = core.snapshot_index() + 1;
                for idx in start..=ci {
                    if let Some(e) = core.entry_at(idx) {
                        newly_committed.push(e.clone());
                    }
                }
            }
        }
        for e in newly_committed {
            self.record_committed_entry(&e);
            self.advance_truth_sm(e.index);
        }

        // 1. Election Safety & 2. Leader Append-Only & 4. Leader Completeness.
        for &id in &node_ids {
            let Some(core) = self.nodes[&id].core.as_ref() else {
                continue;
            };
            if core.role() == Role::Leader {
                let term = core.current_term();

                // Invariant 1: Election Safety (at most one leader per term).
                if let Some(&prev_leader) = self.leaders_by_term.get(&term) {
                    assert_eq!(
                        prev_leader, id,
                        "seed {}: Election Safety violation in term {}: both node {} and node {} led",
                        self.seed, term.0, prev_leader, id
                    );
                } else {
                    self.leaders_by_term.insert(term, id);
                }

                // Invariant 2: Leader Append-Only.
                let seen = self.leader_logs.entry((id, term)).or_default();
                let snap_idx = core.snapshot_index();
                for (&idx, (prev_term, prev_kind, prev_payload)) in seen.iter() {
                    if idx > snap_idx {
                        let cur = core.entry_at(idx).unwrap_or_else(|| {
                            panic!(
                                "seed {}: Leader Append-Only violation: node {} deleted index {} in term {}",
                                self.seed, id, idx, term.0
                            )
                        });
                        assert_eq!(
                            (cur.term, cur.kind, cur.payload.as_slice()),
                            (*prev_term, *prev_kind, prev_payload.as_slice()),
                            "seed {}: Leader Append-Only violation: node {} mutated index {} in term {}",
                            self.seed,
                            id,
                            idx,
                            term.0
                        );
                    }
                }
                for idx in (snap_idx + 1)..=core.last_log_index() {
                    if let Some(e) = core.entry_at(idx) {
                        seen.entry(idx)
                            .or_insert_with(|| (e.term, e.kind, e.payload.clone()));
                    }
                }

                // Invariant 4: Leader Completeness.
                // A leader in `term` MUST contain every entry committed in any term `<= term`.
                for (&c_idx, (c_term, c_kind, c_payload)) in &self.committed_truth {
                    if *c_term > term {
                        continue;
                    }
                    if c_idx > snap_idx {
                        let e = core.entry_at(c_idx).unwrap_or_else(|| {
                            panic!(
                                "seed {}: Leader Completeness violation: leader {} (term {}) missing committed idx {} (snap={})",
                                self.seed, id, term.0, c_idx, snap_idx
                            )
                        });
                        assert_eq!(
                            (e.term, e.kind, e.payload.as_slice()),
                            (*c_term, *c_kind, c_payload.as_slice()),
                            "seed {}: Leader Completeness violation: leader {} (term {}) disagrees on committed idx {}",
                            self.seed,
                            id,
                            term.0,
                            c_idx
                        );
                    } else if c_idx == snap_idx {
                        assert_eq!(
                            core.snapshot_term(),
                            *c_term,
                            "seed {}: Leader Completeness snapshot_term mismatch at idx {}",
                            self.seed,
                            c_idx
                        );
                    }
                }
            }
        }

        // 3. Log Matching across every pair of live nodes.
        let live_ids: Vec<NodeId> = node_ids
            .iter()
            .copied()
            .filter(|id| self.nodes[id].core.is_some())
            .collect();
        for i in 0..live_ids.len() {
            for j in (i + 1)..live_ids.len() {
                let a = self.nodes[&live_ids[i]].core.as_ref().unwrap();
                let b = self.nodes[&live_ids[j]].core.as_ref().unwrap();
                let lo = a.snapshot_index().max(b.snapshot_index()) + 1;
                let hi = a.last_log_index().min(b.last_log_index());
                if lo > hi {
                    continue;
                }
                let mut matched_hi = None;
                for idx in (lo..=hi).rev() {
                    if a.term_at(idx) == b.term_at(idx) {
                        matched_hi = Some(idx);
                        break;
                    }
                }
                if let Some(m) = matched_hi {
                    for idx in lo..=m {
                        assert_eq!(
                            a.entry_at(idx),
                            b.entry_at(idx),
                            "seed {}: Log Matching violation between node {} and node {} at idx {} (matched up to {})",
                            self.seed,
                            live_ids[i],
                            live_ids[j],
                            idx,
                            m
                        );
                    }
                }
            }
        }

        // 6. Durable Commit: whatever a leader counts as committed is on the disk of a quorum
        // of its voters, so no crash of a minority can lose it.
        if !self.scenario.enable_reconfig {
            for &id in &live_ids {
                let core = self.nodes[&id].core.as_ref().unwrap();
                if core.role() != Role::Leader {
                    continue;
                }
                let start = (self.durable_checked + 1).max(core.snapshot_index() + 1);
                for idx in start..=core.commit_index() {
                    let term = core.term_at(idx).unwrap();
                    let durable = core
                        .config()
                        .voters
                        .iter()
                        .filter(|&&v| self.on_disk(v, idx, term))
                        .count();
                    assert!(
                        durable >= core.config().quorum_size(),
                        "seed {}: Durable Commit violation: leader {id} committed idx {idx} durable on only {durable} voters",
                        self.seed
                    );
                }
                self.durable_checked = self.durable_checked.max(core.commit_index());
            }
        }

        // 7. Lease Safety: while a leader holds its lease, no node leads a later term and no
        // entry of a later term is committed.
        let newest_committed_term = self.committed_truth.values().next_back().map(|e| e.0);
        for &id in &live_ids {
            if !self.holds_lease(id) {
                continue;
            }
            let term = self.core(id).current_term();
            for &other in &live_ids {
                let c = self.core(other);
                assert!(
                    !(c.is_leader() && c.current_term() > term),
                    "seed {}: Lease Safety violation: node {other} leads term {} while node {id} holds a term {} lease",
                    self.seed,
                    c.current_term().0,
                    term.0
                );
            }
            assert!(
                newest_committed_term.is_none_or(|t| t <= term),
                "seed {}: Lease Safety violation: a later term committed while node {id} holds a term {} lease",
                self.seed,
                term.0
            );
        }
    }

    fn holds_lease(&self, id: NodeId) -> bool {
        self.nodes[&id]
            .core
            .as_ref()
            .and_then(RaftCore::lease_until_ms)
            .is_some_and(|until| self.local_ms(id) < until)
    }

    fn run(mut self) {
        // Phase 1: Chaos with fault injection.
        for _ in 0..self.scenario.chaos_steps {
            self.now_ms += 20;
            self.deliver_ready_wal();
            self.deliver_ready_net();
            self.tick_all();
            self.inject_faults();
            self.assert_invariants();
        }

        // Phase 2: Heal everything and verify Liveness + Convergence!
        self.blocked.clear();
        self.disk_stall_until.clear();
        self.scenario.drop_pct = 0;
        self.scenario.dup_pct = 0;
        self.scenario.max_net_delay_ms = 4;
        self.scenario.max_wal_delay_ms = 2;

        let all_ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in all_ids {
            self.restart_node(id);
        }

        let mut post_heal_proposal: Option<(NodeId, LeaderTerm, u64)> = None;
        let mut post_heal_read_baseline: Option<u64> = None;
        let mut post_heal_read_req_leader: Option<(NodeId, LeaderTerm)> = None;
        let mut converged = false;

        for _ in 0..250 {
            self.now_ms += 20;
            self.deliver_ready_wal();
            self.deliver_ready_net();
            self.tick_all();
            self.assert_invariants();

            let leaders = self.current_leaders();
            let best_leader = leaders
                .iter()
                .copied()
                .max_by_key(|id| self.nodes[id].core.as_ref().unwrap().current_term());

            if let Some(best_lid) = best_leader {
                let best_term = self.nodes[&best_lid].core.as_ref().unwrap().current_term();
                let best_applied = self.nodes[&best_lid].core.as_ref().unwrap().applied_index();
                let need_propose = match post_heal_proposal {
                    None => true,
                    Some((orig_lid, orig_term, orig_idx)) => {
                        best_applied < orig_idx && (orig_lid != best_lid || orig_term != best_term)
                    }
                };
                if need_propose {
                    let seq = self.next_proposal_seq;
                    self.next_proposal_seq += 1;
                    let mut effects = Vec::new();
                    let best_now = self.local_ms(best_lid);
                    let assigned = self.nodes.get_mut(&best_lid).and_then(|n| {
                        n.core
                            .as_mut()?
                            .propose_batch(
                                vec![seq.to_le_bytes().to_vec()],
                                None,
                                best_now,
                                &mut effects,
                            )
                            .ok()
                            .and_then(|v| v.first().map(|&(idx, _)| idx))
                    });
                    if !effects.is_empty() {
                        self.process_effects(best_lid, effects);
                    }
                    if let Some(idx) = assigned {
                        post_heal_proposal = Some((best_lid, best_term, idx));
                        post_heal_read_baseline = None;
                        post_heal_read_req_leader = None;
                    }
                }
            }

            if let Some((_, _, target_idx)) = post_heal_proposal
                && let Some(lid) = best_leader
            {
                let (leader_term, leader_applied, voters, leader_sm) = {
                    let node = &self.nodes[&lid];
                    let core = node.core.as_ref().unwrap();
                    (
                        core.current_term(),
                        core.applied_index(),
                        core.config().voters.clone(),
                        node.sm.clone(),
                    )
                };
                if leader_applied >= target_idx {
                    let need_read = post_heal_read_baseline.is_none()
                        || post_heal_read_req_leader != Some((lid, leader_term));
                    if need_read {
                        post_heal_read_baseline = Some(self.completed_reads);
                        post_heal_read_req_leader = Some((lid, leader_term));
                        let _ = self.issue_read_index_on_leader(lid);
                    }
                    let read_ok =
                        post_heal_read_baseline.is_some_and(|base| self.completed_reads > base);
                    let all_voters_match = voters.iter().all(|vid| {
                        self.nodes.get(vid).is_some_and(|n| {
                            n.core
                                .as_ref()
                                .is_some_and(|c| c.applied_index() >= target_idx)
                                && n.sm == leader_sm
                        })
                    });
                    if all_voters_match && read_ok {
                        converged = true;
                        break;
                    }
                }
            }
        }

        if !converged {
            let mut summary = String::new();
            for (&id, n) in &self.nodes {
                if let Some(c) = n.core.as_ref() {
                    let peers_info: Vec<(NodeId, Option<u64>)> = c
                        .config()
                        .all_peers(id)
                        .into_iter()
                        .map(|pid| (pid, c.peer_match_index(pid)))
                        .collect();
                    summary.push_str(&format!(
                        "\n  node {id}: role={:?} term={} last={} persisted={} commit={} applied={} snap={} voters={:?} learners={:?} peers={peers_info:?} sm={:?}",
                        c.role(),
                        c.current_term().0,
                        c.last_log_index(),
                        c.persisted_index(),
                        c.commit_index(),
                        c.applied_index(),
                        c.snapshot_index(),
                        c.config().voters,
                        c.config().learners,
                        n.sm
                    ));
                }
            }
            panic!(
                "seed {}: cluster failed liveness/convergence after partition heal (post_heal_proposal={post_heal_proposal:?}, completed_reads={}, leaders={:?}){summary}",
                self.seed,
                self.completed_reads,
                self.current_leaders()
            );
        }
    }
}

fn run_seed_range(start: u64, count: u64, make_scenario: impl Fn(u64) -> Scenario) {
    for seed in start..(start + count) {
        let sim = Simulator::new(seed, make_scenario(seed));
        sim.run();
    }
}

#[test]
fn dst_basic_elections_and_commits_1000_seeds() {
    run_seed_range(0, 1_000, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 3 != 0,
        check_quorum: true,
        drop_pct: 10,
        dup_pct: 5,
        max_net_delay_ms: 25,
        max_wal_delay_ms: 10,
        enable_partitions: false,
        enable_crashes: false,
        enable_snapshots: false,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 45,
    });
}

#[test]
fn dst_asymmetric_partitions_and_heal_1500_seeds() {
    run_seed_range(1_000, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 2 == 0,
        check_quorum: true,
        drop_pct: 12,
        dup_pct: 8,
        max_net_delay_ms: 30,
        max_wal_delay_ms: 12,
        enable_partitions: true,
        enable_crashes: false,
        enable_snapshots: false,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 55,
    });
}

#[test]
fn dst_crash_restart_and_async_wal_1500_seeds() {
    run_seed_range(2_500, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 3 != 0,
        check_quorum: true,
        drop_pct: 8,
        dup_pct: 5,
        max_net_delay_ms: 20,
        max_wal_delay_ms: 30,
        enable_partitions: seed % 2 == 0,
        enable_crashes: true,
        enable_snapshots: false,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 55,
    });
}

#[test]
fn dst_snapshots_and_install_snapshot_1500_seeds() {
    run_seed_range(4_000, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: true,
        check_quorum: true,
        drop_pct: 10,
        dup_pct: 6,
        max_net_delay_ms: 25,
        max_wal_delay_ms: 15,
        enable_partitions: true,
        enable_crashes: true,
        enable_snapshots: true,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 60,
    });
}

#[test]
fn dst_dynamic_membership_reconfig_1500_seeds() {
    run_seed_range(5_500, 1_500, |seed| Scenario {
        node_count: 3,
        pre_vote: seed % 4 != 0,
        check_quorum: true,
        drop_pct: 8,
        dup_pct: 4,
        max_net_delay_ms: 20,
        max_wal_delay_ms: 12,
        enable_partitions: seed % 2 == 0,
        enable_crashes: true,
        enable_snapshots: seed % 2 == 1,
        enable_reconfig: true,
        enable_read_index: false,
        chaos_steps: 65,
    });
}

#[test]
fn dst_read_index_linearizability_1500_seeds() {
    run_seed_range(7_000, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 2 == 0,
        check_quorum: true,
        drop_pct: 10,
        dup_pct: 6,
        max_net_delay_ms: 25,
        max_wal_delay_ms: 15,
        enable_partitions: true,
        enable_crashes: true,
        enable_snapshots: seed % 3 == 0,
        enable_reconfig: false,
        enable_read_index: true,
        chaos_steps: 55,
    });
}

#[test]
fn dst_prevote_prevents_partitioned_term_inflation() {
    let mut sim = Simulator::new(
        42_4242,
        Scenario {
            node_count: 3,
            pre_vote: true,
            check_quorum: true,
            drop_pct: 0,
            dup_pct: 0,
            max_net_delay_ms: 4,
            max_wal_delay_ms: 2,
            enable_partitions: false,
            enable_crashes: false,
            enable_snapshots: false,
            enable_reconfig: false,
            enable_read_index: false,
            chaos_steps: 0,
        },
    );

    // Elect initial leader cleanly.
    let mut initial_leader = None;
    for _ in 0..40 {
        sim.now_ms += 20;
        sim.deliver_ready_wal();
        sim.deliver_ready_net();
        sim.tick_all();
        sim.assert_invariants();
        if let Some(&lid) = sim.current_leaders().first() {
            initial_leader = Some(lid);
            break;
        }
    }
    let leader_id = initial_leader.expect("initial leader elected");
    let term_before = sim.nodes[&leader_id].core.as_ref().unwrap().current_term();
    let victim = [1u64, 2, 3]
        .into_iter()
        .find(|&id| id != leader_id)
        .unwrap();

    // Partition `victim` for 2,000 ms (many election timeouts).
    for other in [1u64, 2, 3] {
        if other != victim {
            sim.blocked.insert((victim, other), true);
            sim.blocked.insert((other, victim), true);
        }
    }
    for _ in 0..100 {
        sim.now_ms += 20;
        sim.deliver_ready_wal();
        sim.deliver_ready_net();
        sim.tick_all();
        sim.assert_invariants();
    }

    // Victim must NOT have inflated its term while isolated!
    assert_eq!(
        sim.nodes[&victim].core.as_ref().unwrap().current_term(),
        term_before,
        "PreVote must prevent partitioned node from inflating its term"
    );

    // Heal partition and run for another 600 ms: healthy leader must keep leadership at same term!
    sim.blocked.clear();
    for _ in 0..30 {
        sim.now_ms += 20;
        sim.deliver_ready_wal();
        sim.deliver_ready_net();
        sim.tick_all();
        sim.assert_invariants();
    }
    assert_eq!(
        sim.nodes[&leader_id].core.as_ref().unwrap().role(),
        Role::Leader,
        "reconnecting partitioned node must not disrupt healthy leader"
    );
    assert_eq!(
        sim.nodes[&leader_id].core.as_ref().unwrap().current_term(),
        term_before,
        "cluster term must remain unchanged after partitioned node reconnects"
    );
}

#[test]
fn dst_chaos_all_faults_combined_1500_seeds() {
    run_seed_range(8_500, 1_500, |seed| Scenario {
        node_count: if seed % 2 == 0 { 3 } else { 5 },
        pre_vote: seed % 2 == 0,
        check_quorum: true,
        drop_pct: 15,
        dup_pct: 10,
        max_net_delay_ms: 35,
        max_wal_delay_ms: 25,
        enable_partitions: true,
        enable_crashes: true,
        enable_snapshots: true,
        enable_reconfig: true,
        enable_read_index: true,
        chaos_steps: 65,
    });
}

// --- Targeted Adversarial Regression Tests (Blockers #1, #2, #4) ---

/// Blocker #1 regression: Raft §6 4-node disjoint-quorum counterexample.
///
/// A newly elected leader MUST reject `propose_conf_change` until its current-term
/// `Noop` commit barrier is committed (`commit_index >= leader_noop_index`), even
/// when `last_config_index <= commit_index`.
#[test]
fn dst_blocker1_conf_change_rejected_before_current_term_noop_commit() {
    let cfg = ClusterConfig::voters_only((1..=4u64).map(|id| (id, node_addr(id))).collect());

    let mut nodes: BTreeMap<NodeId, RaftCore> = BTreeMap::new();
    for id in 1..=4u64 {
        let mut c = RaftCoreConfig::new(id);
        c.pre_vote = false;
        c.check_quorum = true;
        c.election_timeout_min_ms = 100;
        c.election_timeout_max_ms = 101;
        c.rng_seed = id;
        nodes.insert(
            id,
            RaftCore::new(c, cfg.clone(), RecoveredState::default(), 0),
        );
    }

    // Drive node 1 to win term 1 and commit its term-1 Noop at index 1 across {1, 2, 3}.
    let mut eff1 = Vec::new();
    nodes.get_mut(&1).unwrap().tick(200, &mut eff1);
    let mut rpcs_from_1 = Vec::new();
    for eff in eff1 {
        if let RaftEffect::Persist(req) = eff {
            let mut post = Vec::new();
            nodes.get_mut(&1).unwrap().on_persisted(
                PersistAck {
                    persist_id: req.persist_id,
                },
                200,
                &mut post,
            );
            for pe in post {
                if let RaftEffect::SendRpc { to, rpc } = pe {
                    rpcs_from_1.push((to, rpc));
                }
            }
        }
    }
    for (to, rpc) in rpcs_from_1 {
        if to == 2 || to == 3 {
            let mut feff = Vec::new();
            nodes.get_mut(&to).unwrap().handle_rpc(rpc, 200, &mut feff);
            for fe in feff {
                if let RaftEffect::Persist(req) = fe {
                    let mut resp_effs = Vec::new();
                    nodes.get_mut(&to).unwrap().on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        200,
                        &mut resp_effs,
                    );
                    for re in resp_effs {
                        if let RaftEffect::SendRpc { to: 1, rpc: r } = re {
                            let mut leff = Vec::new();
                            nodes.get_mut(&1).unwrap().handle_rpc(r, 200, &mut leff);
                            for le in leff {
                                if let RaftEffect::Persist(lreq) = le {
                                    let mut dummy = Vec::new();
                                    nodes.get_mut(&1).unwrap().on_persisted(
                                        PersistAck {
                                            persist_id: lreq.persist_id,
                                        },
                                        200,
                                        &mut dummy,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(nodes[&1].role(), Role::Leader);
    assert_eq!(nodes[&1].current_term(), LeaderTerm(1));

    // Now elect node 2 in term 2 via votes from {2, 3, 4} (after lease expires at t=500).
    // Node 2 has `last_config_index == 0 <= commit_index == 0`, and immediately appends its
    // term-2 Noop at index 1 (NOT yet committed!).
    let mut eff2 = Vec::new();
    nodes.get_mut(&2).unwrap().tick(500, &mut eff2);
    let mut req_votes_from_2 = Vec::new();
    for eff in eff2 {
        if let RaftEffect::Persist(req) = eff {
            let mut post = Vec::new();
            nodes.get_mut(&2).unwrap().on_persisted(
                PersistAck {
                    persist_id: req.persist_id,
                },
                500,
                &mut post,
            );
            for pe in post {
                if let RaftEffect::SendRpc { to, rpc } = pe {
                    req_votes_from_2.push((to, rpc));
                }
            }
        }
    }
    let mut noop_rpcs = Vec::new();
    for (to, rpc) in req_votes_from_2 {
        if to == 3 || to == 4 {
            let mut feff = Vec::new();
            nodes.get_mut(&to).unwrap().handle_rpc(rpc, 500, &mut feff);
            for fe in feff {
                if let RaftEffect::Persist(req) = fe {
                    let mut resp_effs = Vec::new();
                    nodes.get_mut(&to).unwrap().on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        500,
                        &mut resp_effs,
                    );
                    for re in resp_effs {
                        if let RaftEffect::SendRpc { to: 2, rpc: r } = re {
                            let mut leff = Vec::new();
                            nodes.get_mut(&2).unwrap().handle_rpc(r, 500, &mut leff);
                            for le in leff {
                                match le {
                                    RaftEffect::Persist(lreq) => {
                                        let mut dummy = Vec::new();
                                        nodes.get_mut(&2).unwrap().on_persisted(
                                            PersistAck {
                                                persist_id: lreq.persist_id,
                                            },
                                            500,
                                            &mut dummy,
                                        );
                                    }
                                    RaftEffect::BroadcastRpc { targets, rpc: brpc } => {
                                        for t in targets {
                                            noop_rpcs.push((t, brpc.clone()));
                                        }
                                    }
                                    RaftEffect::SendRpc { to: t, rpc: srpc } => {
                                        noop_rpcs.push((t, srpc));
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let leader2 = nodes.get_mut(&2).unwrap();
    assert_eq!(leader2.role(), Role::Leader);
    assert_eq!(leader2.current_term(), LeaderTerm(2));
    assert_eq!(
        leader2.commit_index(),
        0,
        "term-2 Noop must not be committed yet"
    );

    // BEFORE term-2 Noop commits: proposing RemoveVoter(1) MUST be rejected with ConfChangeInProgress!
    let mut cc_effs = Vec::new();
    let res =
        leader2.propose_conf_change(ConfChange::RemoveVoter { node_id: 1 }, 500, &mut cc_effs);
    assert_eq!(
        res,
        Err(RaftError::ConfChangeInProgress),
        "leader MUST reject ConfChange before committing its current-term Noop barrier"
    );
    assert!(cc_effs.is_empty());

    // Now deliver node 2's term-2 Noop to followers 3 & 4 so quorum commits index 1.
    for (to, rpc) in noop_rpcs {
        if to == 3 || to == 4 {
            let mut feff = Vec::new();
            nodes.get_mut(&to).unwrap().handle_rpc(rpc, 505, &mut feff);
            for fe in feff {
                if let RaftEffect::Persist(req) = fe {
                    let mut resp_effs = Vec::new();
                    nodes.get_mut(&to).unwrap().on_persisted(
                        PersistAck {
                            persist_id: req.persist_id,
                        },
                        505,
                        &mut resp_effs,
                    );
                    for re in resp_effs {
                        if let RaftEffect::SendRpc { to: 2, rpc: r } = re {
                            let mut leff = Vec::new();
                            nodes.get_mut(&2).unwrap().handle_rpc(r, 505, &mut leff);
                        }
                    }
                }
            }
        }
    }

    assert!(
        nodes[&2].commit_index() >= 1,
        "term-2 Noop must now be committed"
    );
    let mut cc_effs_ok = Vec::new();
    let res_ok = nodes.get_mut(&2).unwrap().propose_conf_change(
        ConfChange::RemoveVoter { node_id: 1 },
        510,
        &mut cc_effs_ok,
    );
    assert!(
        res_ok.is_ok(),
        "ConfChange must succeed once current-term Noop has committed, got {res_ok:?}"
    );
}

/// Blocker #2 regression: Election Safety on duplicate `RequestVote` before `voted_for`
/// (or a higher term for a denied vote) is persisted to WAL. Votes arrive after the
/// start-up window in which a fresh core refuses them.
#[test]
fn dst_blocker2_duplicate_request_vote_before_hard_state_durable_no_split_vote() {
    let cfg = ClusterConfig::voters_only((1..=3u64).map(|id| (id, node_addr(id))).collect());

    // Start node 2 with `term = 1, voted_for = None` ALREADY durable on disk!
    // (This is the exact scenario where `persisted_term == current_term` already holds
    // while `voted_for` transitions `None -> Some(1)` with an in-flight WAL persist.)
    let durable_before = RecoveredState {
        hard_state: HardState {
            term: LeaderTerm(1),
            voted_for: None,
        },
        snapshot: None,
        entries: Vec::new(),
    };
    let mut core_cfg = RaftCoreConfig::new(2);
    core_cfg.pre_vote = false;
    core_cfg.check_quorum = true;
    core_cfg.rng_seed = 2;

    let mut node2 = RaftCore::new(core_cfg.clone(), cfg.clone(), durable_before.clone(), 0);

    // 1. First RequestVote from candidate 1 in term 1 -> enqueues Persist(term=1, voted_for=Some(1))
    //    and MUST NOT emit RequestVoteResp yet.
    let rv1 = RaftRpc::RequestVote {
        term: LeaderTerm(1),
        candidate_id: 1,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let mut eff1 = Vec::new();
    node2.handle_rpc(rv1.clone(), 200, &mut eff1);
    assert!(
        !eff1.iter().any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "first RequestVote must defer response until voted_for is durable"
    );
    let persist_id_1 = eff1
        .iter()
        .find_map(|e| match e {
            RaftEffect::Persist(req) => Some(req.persist_id),
            _ => None,
        })
        .expect("must emit Persist for voted_for=Some(1)");

    // 2. Duplicate RequestVote from candidate 1 arrives BEFORE `on_persisted`!
    //    MUST NOT send `RequestVoteResp { vote_granted: true }` early!
    let mut eff_dup = Vec::new();
    node2.handle_rpc(rv1, 202, &mut eff_dup);
    assert!(
        !eff_dup
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "duplicate RequestVote BEFORE voted_for is durable MUST NOT emit early RequestVoteResp!"
    );

    // 3. Also verify crash BEFORE `on_persisted` preserves Election Safety: restarting from
    //    `durable_before` still has `voted_for = None`, and zero vote_granted RPC was ever sent!
    let mut crashed_restarted = RaftCore::new(core_cfg.clone(), cfg.clone(), durable_before, 20);
    let mut eff_other = Vec::new();
    crashed_restarted.handle_rpc(
        RaftRpc::RequestVote {
            term: LeaderTerm(1),
            candidate_id: 3,
            last_log_index: 0,
            last_log_term: LeaderTerm(0),
            force: false,
        },
        220,
        &mut eff_other,
    );
    assert!(
        !eff_other
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "restarted node must persist vote for candidate 3 before replying"
    );

    // 4. On the non-crashed node2, once `on_persisted(persist_id_1)` fires, BOTH deferred
    //    responses are released safely after durability!
    let mut eff_ack = Vec::new();
    node2.on_persisted(
        PersistAck {
            persist_id: persist_id_1,
        },
        205,
        &mut eff_ack,
    );
    let granted_count = eff_ack
        .iter()
        .filter(|e| {
            matches!(
                e,
                RaftEffect::SendRpc {
                    to: 1,
                    rpc: RaftRpc::RequestVoteResp {
                        term: LeaderTerm(1),
                        from: 2,
                        vote_granted: true,
                    },
                }
            )
        })
        .count();
    assert_eq!(
        granted_count, 2,
        "both original and duplicate RequestVoteResp must release strictly after durability"
    );

    // 5. Denied RequestVote carrying an unpersisted higher term MUST also be deferred!
    //    Give node2 a log entry at (1, term=1) so a stale-log candidate in term 2 is denied.
    let with_log = RecoveredState {
        hard_state: HardState {
            term: LeaderTerm(1),
            voted_for: Some(1),
        },
        snapshot: None,
        entries: vec![LogEntry {
            index: 1,
            term: LeaderTerm(1),
            kind: EntryKind::Normal,
            payload: b"x".to_vec(),
        }],
    };
    let mut node2_log = RaftCore::new(core_cfg, cfg, with_log, 0);
    let stale_rv = RaftRpc::RequestVote {
        term: LeaderTerm(2),
        candidate_id: 3,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let mut eff_deny1 = Vec::new();
    node2_log.handle_rpc(stale_rv.clone(), 210, &mut eff_deny1);
    assert!(
        !eff_deny1
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "denied RequestVote bumping term 1->2 must wait for WAL persist"
    );
    let mut eff_deny2 = Vec::new();
    node2_log.handle_rpc(stale_rv, 211, &mut eff_deny2);
    assert!(
        !eff_deny2
            .iter()
            .any(|e| matches!(e, RaftEffect::SendRpc { .. })),
        "duplicate denied RequestVote carrying unpersisted higher term 2 must ALSO be deferred"
    );
}

/// Blocker #4 regression: end-to-end `RaftWal` + `RaftCore` recovery when crashing
/// strictly between `raft.snap` rename and `raft.wal` rotation with a conflicting old WAL.
#[test]
fn dst_blocker4_crash_between_snap_rename_and_wal_rotate_recovers_cleanly() {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "rvisor-dst-blocker4-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    struct DirCleanup(PathBuf);
    impl Drop for DirCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = DirCleanup(dir.clone());

    let cfg = ClusterConfig::voters_only((1..=3u64).map(|id| (id, node_addr(id))).collect());

    // Step 1: Write old-term WAL entries 1..=5 in term 1 into `dir/raft.wal`.
    {
        let (mut wal, _) = RaftWal::open_and_recover(&dir, WalDurability::Fdatasync).unwrap();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: LeaderTerm(1),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: (1..=5u64)
                .map(|i| LogEntry {
                    index: i,
                    term: LeaderTerm(1),
                    kind: EntryKind::Normal,
                    payload: format!("stale-{i}").into_bytes(),
                })
                .collect(),
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }

    // Step 2: Produce a valid `raft.snap` at (index=3, term=2) with HardState (term=4, None)
    // in a sibling dir, then copy ONLY `raft.snap` into `dir` to simulate crashing between
    // `raft.snap` rename and `raft.wal` rotation!
    let snap_src_dir = dir.join("snap-src");
    let snap = Snapshot {
        last_included_index: 3,
        last_included_term: LeaderTerm(2),
        config: cfg.clone(),
        data: SimSm::default().encode_snapshot().into(),
    };
    {
        let (mut src_wal, _) =
            RaftWal::open_and_recover(&snap_src_dir, WalDurability::Fdatasync).unwrap();
        src_wal
            .apply_persist_group(&[PersistRequest {
                persist_id: 1,
                hard_state: Some(HardState {
                    term: LeaderTerm(4),
                    voted_for: None,
                }),
                truncate_after: None,
                entries: Vec::new(),
                snapshot: Some(snap.clone()),
                snapshot_suffix: Vec::new(),
            }])
            .unwrap();
    }
    fs::copy(snap_src_dir.join("raft.snap"), dir.join("raft.snap")).unwrap();

    // Step 3: Recover `RaftWal` + construct `RaftCore`.
    let (mut wal, recovered) = RaftWal::open_and_recover(&dir, WalDurability::Fdatasync).unwrap();
    assert_eq!(recovered.hard_state.term, LeaderTerm(4));
    assert_eq!(recovered.hard_state.voted_for, None);
    assert!(
        recovered.entries.is_empty(),
        "conflicting old-term WAL entries 4..=5 MUST be discarded"
    );

    let mut core = RaftCore::new(RaftCoreConfig::new(2), cfg, recovered, 0);
    assert_eq!(core.current_term(), LeaderTerm(4));
    assert_eq!(core.snapshot_index(), 3);
    assert_eq!(core.last_log_index(), 3);

    // Step 4: Append entry 4 from the new term-4 leader and verify it persists & recovers cleanly.
    let mut effects = Vec::new();
    core.handle_rpc(
        RaftRpc::AppendEntries {
            term: LeaderTerm(4),
            leader_id: 1,
            prev_log_index: 3,
            prev_log_term: LeaderTerm(2),
            leader_commit: 4,
            read_ctx: 0,
            entries: vec![LogEntry {
                index: 4,
                term: LeaderTerm(4),
                kind: EntryKind::Normal,
                payload: b"fresh-entry-4".to_vec(),
            }],
        },
        10,
        &mut effects,
    );
    for eff in effects {
        if let RaftEffect::Persist(req) = eff {
            wal.apply_persist_group(&[req]).unwrap();
        }
    }
    drop(wal);

    let (_, recovered2) = RaftWal::open_and_recover(&dir, WalDurability::Fdatasync).unwrap();
    assert_eq!(recovered2.hard_state.term, LeaderTerm(4));
    assert_eq!(recovered2.entries.len(), 1);
    assert_eq!(recovered2.entries[0].index, 4);
    assert_eq!(recovered2.entries[0].term, LeaderTerm(4));
    assert_eq!(recovered2.entries[0].payload, b"fresh-entry-4");
}

// --- Issue 301: outcome-unknown proposals, replies off the sync path ---

fn quiet_scenario() -> Scenario {
    Scenario {
        node_count: 3,
        pre_vote: true,
        check_quorum: true,
        drop_pct: 0,
        dup_pct: 0,
        max_net_delay_ms: 4,
        max_wal_delay_ms: 2,
        enable_partitions: false,
        enable_crashes: false,
        enable_snapshots: false,
        enable_reconfig: false,
        enable_read_index: false,
        chaos_steps: 0,
    }
}

/// Why a proposal that was appended before its leader was deposed cannot be answered with a
/// clean rejection: the entry reached one follower, the leader lost leadership without ever
/// seeing an acknowledgement, and the entry then committed under the next leader.
#[test]
fn dst_entry_of_deposed_leader_commits_under_next_leader() {
    let mut sim = Simulator::new(301_001, quiet_scenario());
    let leader = sim.run_until_leader();
    let term = sim.core(leader).current_term();
    let others: Vec<NodeId> = (1..=3).filter(|&id| id != leader).collect();
    let (reached, cut_off) = (others[0], others[1]);

    sim.block_both(leader, cut_off);
    sim.blocked.insert((reached, leader), true);
    let payload = b"in-doubt".to_vec();
    let idx = sim.propose_on(leader, &payload);

    for _ in 0..200 {
        sim.step();
        if sim.committed_truth.contains_key(&idx) {
            break;
        }
    }
    assert!(
        sim.leadership_lost.contains(&leader),
        "the leader must report LeadershipLost for its pending proposal"
    );
    assert_ne!(sim.core(leader).role(), Role::Leader);
    assert!(sim.core(leader).commit_index() < idx);
    assert_eq!(
        sim.committed_truth.get(&idx),
        Some(&(term, EntryKind::Normal, payload)),
        "the deposed leader's entry committed under the next leader"
    );
}

fn others(leader: NodeId) -> Vec<NodeId> {
    (1..=3).filter(|&id| id != leader).collect()
}

fn settle(sim: &mut Simulator, leader: NodeId) {
    for _ in 0..50 {
        sim.step();
        if sim.core(leader).commit_index() >= sim.core(leader).last_log_index() {
            return;
        }
    }
    panic!("seed {}: leader {leader} did not catch up", sim.seed);
}

/// A follower whose disk stalls for five check-quorum windows still answers heartbeats at
/// once, so neither one stalled follower nor a stalled majority deposes a healthy leader;
/// with a majority stalled nothing commits until a follower's sync lands.
#[test]
fn dst_stalled_follower_disks_do_not_depose_leader() {
    let mut sim = Simulator::new(301_002, quiet_scenario());
    let leader = sim.run_until_leader();
    let term = sim.core(leader).current_term();
    let followers = others(leader);
    let stall_ms = 1_000;

    sim.stall_disk(followers[0], stall_ms);
    let before = sim.core(leader).commit_index();
    for _ in 0..stall_ms / 20 {
        sim.propose_on(leader, b"one-stalled");
        sim.step();
    }
    assert_eq!(sim.current_leaders(), vec![leader]);
    assert_eq!(sim.core(leader).current_term(), term);
    assert!(sim.core(leader).commit_index() > before);
    settle(&mut sim, leader);

    let frozen = sim.core(leader).commit_index();
    sim.stall_disk(followers[0], stall_ms);
    sim.stall_disk(followers[1], stall_ms);
    let mut last = 0;
    for _ in 0..stall_ms / 20 - 1 {
        last = sim.propose_on(leader, b"majority-stalled");
        sim.step();
        assert_eq!(
            sim.core(leader).commit_index(),
            frozen,
            "committed an entry no follower has synced"
        );
    }
    assert_eq!(sim.current_leaders(), vec![leader]);
    assert_eq!(sim.core(leader).current_term(), term);
    assert!(sim.leadership_lost.is_empty());

    settle(&mut sim, leader);
    assert!(sim.core(leader).commit_index() >= last);
    assert_eq!(sim.core(leader).current_term(), term);
}

/// Every node crashes while both followers' disks are stalled and heartbeats are being
/// answered: no entry the leader committed before the crash is lost after restart.
#[test]
fn dst_crash_with_stalled_follower_disks_loses_no_committed_entry() {
    let mut sim = Simulator::new(301_003, quiet_scenario());
    let leader = sim.run_until_leader();
    let followers = others(leader);
    for _ in 0..5 {
        sim.propose_on(leader, b"durable");
        sim.step();
    }
    settle(&mut sim, leader);
    let committed = sim.committed_truth.clone();
    let commit_before = sim.core(leader).commit_index();
    assert!(committed.len() as u64 >= commit_before);

    sim.stall_disk(followers[0], 10_000);
    sim.stall_disk(followers[1], 10_000);
    for _ in 0..20 {
        sim.propose_on(leader, b"in-doubt");
        sim.step();
    }
    assert_eq!(sim.current_leaders(), vec![leader]);
    assert_eq!(sim.core(leader).commit_index(), commit_before);

    for id in 1..=3 {
        sim.crash_node(id);
    }
    sim.disk_stall_until.clear();
    for id in 1..=3 {
        sim.restart_node(id);
    }
    let new_leader = sim.run_until_leader();
    assert!(sim.core(new_leader).commit_index() >= commit_before);
    for (&idx, (term, kind, payload)) in &committed {
        let e = sim
            .core(new_leader)
            .entry_at(idx)
            .expect("committed entry kept");
        assert_eq!((&e.term, &e.kind, &e.payload), (term, kind, payload));
    }
}

/// Random disk stalls on top of crashes, partitions, snapshots and reads, with the Durable
/// Commit invariant checked on every step.
#[test]
fn dst_disk_stalls_with_crashes_1000_seeds() {
    for seed in 20_000..21_000 {
        let mut sim = Simulator::new(
            seed,
            Scenario {
                node_count: if seed % 2 == 0 { 3 } else { 5 },
                pre_vote: true,
                check_quorum: true,
                drop_pct: 5,
                dup_pct: 5,
                max_net_delay_ms: 20,
                max_wal_delay_ms: 20,
                enable_partitions: seed % 2 == 0,
                enable_crashes: true,
                enable_snapshots: seed % 3 == 0,
                enable_reconfig: false,
                enable_read_index: true,
                chaos_steps: 80,
            },
        );
        sim.disk_stall_pct = 10;
        sim.run();
    }
}

/// Issue 301, leader lease: a leader cut off from both followers stops claiming its lease
/// while it still believes it leads, and before the other two can elect a leader and commit.
#[test]
fn dst_partitioned_leader_lease_ends_before_a_new_leader_commits() {
    let mut sim = Simulator::new(301_004, quiet_scenario());
    let old = sim.run_until_leader();
    let term = sim.core(old).current_term();
    sim.propose_on(old, b"before");
    settle(&mut sim, old);
    assert!(sim.holds_lease(old), "a settled leader holds its lease");

    for f in others(old) {
        sim.block_both(old, f);
    }
    let mut lease_end = None;
    let mut proposed = false;
    for _ in 0..2_000 {
        sim.step_ms(1);
        if lease_end.is_none() && !sim.holds_lease(old) {
            assert_eq!(
                sim.core(old).role(),
                Role::Leader,
                "lease ends before step-down"
            );
            lease_end = Some(sim.now_ms);
        }
        if let Some(&new) = sim
            .current_leaders()
            .iter()
            .find(|&&id| sim.core(id).current_term() > term)
        {
            if !proposed {
                sim.propose_on(new, b"after");
                proposed = true;
            }
            if sim
                .committed_truth
                .values()
                .any(|(_, _, p)| p.as_slice() == b"after")
            {
                let lease_end = lease_end.expect("lease ended");
                assert!(lease_end < sim.now_ms);
                return;
            }
        }
    }
    panic!("no new leader committed a write");
}

/// A follower that answered the lease heartbeat and restarts at once must not hand its vote
/// to another candidate inside the lease: it refuses votes for one election timeout.
#[test]
fn dst_restarted_follower_does_not_break_the_lease() {
    for seed in 0..300 {
        let mut sim = Simulator::new(301_100 + seed, quiet_scenario());
        let leader = sim.run_until_leader();
        let term = sim.core(leader).current_term();
        settle(&mut sim, leader);
        let followers = others(leader);
        let (anchor, other) = (followers[0], followers[1]);

        sim.block_both(leader, other);
        for _ in 0..8 + seed % 8 {
            sim.step();
        }
        assert!(sim.holds_lease(leader), "lease held through the anchor");

        sim.crash_node(anchor);
        sim.restart_node(anchor);
        sim.block_both(leader, anchor);
        let elected = (0..2_000).any(|_| {
            sim.step_ms(1);
            sim.current_leaders()
                .iter()
                .any(|&id| sim.core(id).current_term() > term)
        });
        assert!(elected, "seed {seed}: no new leader was elected");
    }
}

/// Lease Safety over the partition and crash seed mix, with ReadIndex, disk stalls and
/// clocks within ±10% of real time (the 30 ms margin of 80 ms covers that).
#[test]
fn dst_lease_safety_partitions_and_crashes_1000_seeds() {
    for seed in 21_000..22_000 {
        let mut sim = Simulator::new(
            seed,
            Scenario {
                node_count: if seed % 2 == 0 { 3 } else { 5 },
                pre_vote: seed % 3 != 0,
                check_quorum: true,
                drop_pct: 8,
                dup_pct: 5,
                max_net_delay_ms: 30,
                max_wal_delay_ms: 20,
                enable_partitions: true,
                enable_crashes: seed % 2 == 1,
                enable_snapshots: seed % 4 == 0,
                enable_reconfig: seed % 5 == 0,
                enable_read_index: true,
                chaos_steps: 80,
            },
        );
        sim.disk_stall_pct = 5;
        sim.skew_clocks(100);
        sim.run();
    }
}

/// The lease is not dated from the arrival of any reply: an acknowledgement held back by a
/// slow disk (echoing a context the leader already had) arrives after the follower's
/// vote-refusal window has run out. A held reply with a new context is in
/// `dst_lease_ends_before_the_earliest_possible_election`.
#[test]
fn dst_lease_is_dated_from_the_send_not_the_reply() {
    for seed in 0..300 {
        let mut sim = Simulator::new(301_400 + seed, quiet_scenario());
        let leader = sim.run_until_leader();
        let term = sim.core(leader).current_term();
        settle(&mut sim, leader);
        let followers = others(leader);
        let (anchor, other) = (followers[0], followers[1]);

        sim.block_both(leader, other);
        for _ in 0..seed % 8 {
            sim.step();
        }
        sim.stall_disk(anchor, 150);
        sim.propose_on(leader, b"held-back");
        for _ in 0..5 {
            sim.step_ms(1);
        }
        sim.blocked.insert((leader, anchor), true);
        let elected = (0..2_000).any(|_| {
            sim.step_ms(1);
            sim.current_leaders()
                .iter()
                .any(|&id| sim.core(id).current_term() > term)
        });
        assert!(elected, "seed {seed}: no new leader was elected");
    }
}

/// The adversary for the lease: 1 ms network and steps, synchronous disks, clocks within
/// ±10% of real time, and a candidate that retries every few ms. The old leader is cut off
/// from the anchor follower right after the anchor's last acknowledgement, which in odd seeds
/// is held in the network for longer than the margin. Half the seeds put the leader's clock
/// at -10% and the anchor's at +10%. A new leader is then elected as soon as the anchor's
/// refusal window allows. The 14 ms margin is about the least ±10% needs over 80 ms, so the
/// closest seed has a few ms of slack: a lease 5 ms longer, or one dated from when a reply
/// arrived, fails here.
#[test]
fn dst_lease_ends_before_the_earliest_possible_election() {
    const LEASE_MARGIN_MS: u64 = 14;
    let mut min_slack = i64::MAX;
    for seed in 0..400u64 {
        let mut sim = Simulator::new(
            301_800 + seed,
            Scenario {
                max_net_delay_ms: 1,
                max_wal_delay_ms: 0,
                ..quiet_scenario()
            },
        );
        sim.skew_clocks(100);
        for id in 1..=3 {
            sim.nodes.get_mut(&id).unwrap().core_cfg.lease_margin_ms = LEASE_MARGIN_MS;
            sim.crash_node(id);
            sim.restart_node(id);
        }
        let leader = sim.run_until_leader();
        let term = sim.core(leader).current_term();
        settle(&mut sim, leader);
        let followers = others(leader);
        let (anchor, eager) = (followers[0], followers[1]);
        if seed % 4 < 2 {
            sim.set_clock_rate(leader, 900);
            sim.set_clock_rate(anchor, 1100);
        }

        sim.block_both(leader, eager);
        let node = sim.nodes.get_mut(&eager).unwrap();
        node.core_cfg.election_timeout_min_ms = 2;
        node.core_cfg.election_timeout_max_ms = 4;
        sim.crash_node(eager);
        sim.restart_node(eager);
        for _ in 0..seed % 40 {
            sim.step_ms(1);
        }

        sim.hold_reply = Some((anchor, leader, if seed % 2 == 1 { 60 } else { 0 }));
        while sim.held_replies == 0 {
            sim.step_ms(1);
        }
        sim.blocked.insert((leader, anchor), true);

        let mut lease_end = None;
        let elected_at = (0..3_000).find_map(|_| {
            sim.step_ms(1);
            if lease_end.is_none() && !sim.holds_lease(leader) {
                lease_end = Some(sim.now_ms);
            }
            sim.current_leaders()
                .iter()
                .any(|&id| sim.core(id).current_term() > term)
                .then_some(sim.now_ms)
        });
        let elected_at = elected_at.unwrap_or_else(|| panic!("seed {seed}: no new leader"));
        let lease_end = lease_end.unwrap_or_else(|| panic!("seed {seed}: lease never ended"));
        let slack = elected_at as i64 - lease_end as i64;
        assert!(
            slack >= 0,
            "seed {seed}: lease outlived the election by {}",
            -slack
        );
        min_slack = min_slack.min(slack);
    }
    eprintln!("minimum slack between lease end and the next leader: {min_slack} ms");
    assert!(
        min_slack <= 5,
        "the adversary no longer elects close to the lease end"
    );
}

/// Issue #2392: hold one term-1 AppendEntries request across its sender's re-election in a
/// higher term, then release it to a follower that already learned the higher term. The
/// resulting stale-term rejection (stamped with the leader's current term) must neither
/// confirm a pending ReadIndex round nor refresh check-quorum contact to keep an isolated
/// leader in its role.
#[test]
fn dst_held_append_across_reelection_does_not_confirm_read_round_or_extend_quorum() {
    let mut sim = Simulator::new(
        302_392,
        Scenario {
            max_net_delay_ms: 1,
            max_wal_delay_ms: 0,
            ..quiet_scenario()
        },
    );
    let leader = sim.run_until_leader();
    let term1 = sim.core(leader).current_term();
    settle(&mut sim, leader);
    let followers = others(leader);
    let (held_peer, other) = (followers[0], followers[1]);

    // Trigger a ReadIndex heartbeat in term 1 and capture the AppendEntries sent to `held_peer`.
    let _ = sim.issue_read_index_on_leader(leader);
    let held_pos = sim
        .net
        .iter()
        .position(|m| {
            m.from == leader
                && m.to == held_peer
                && matches!(m.rpc, RaftRpc::AppendEntries { term, .. } if term == term1)
        })
        .expect("expected term-1 AppendEntries to held_peer");
    let held_msg = sim.net.remove(held_pos);

    // Isolate all three nodes while `leader` steps down on check-quorum so neither follower
    // can form a quorum yet and `held_peer` never sees `held_msg`.
    sim.block_both(leader, held_peer);
    sim.block_both(leader, other);
    sim.block_both(other, held_peer);
    for _ in 0..500 {
        sim.step_ms(1);
        if !sim.core(leader).is_leader() {
            break;
        }
    }
    assert!(
        !sim.core(leader).is_leader(),
        "isolated leader must step down on check-quorum"
    );

    // Unblock `leader <-> other` so they form a quorum. If `other` wins first, transfer
    // leadership back to `leader` so `leader` is deterministically re-elected in a higher term.
    sim.blocked.remove(&(leader, other));
    sim.blocked.remove(&(other, leader));
    let mut transfer_requested = false;
    let mut reelected = false;
    for _ in 0..2_000 {
        sim.step_ms(1);
        if sim.core(leader).is_leader() && sim.core(leader).current_term() > term1 {
            reelected = true;
            break;
        }
        if !transfer_requested && sim.core(other).is_leader() {
            let now = sim.local_ms(other);
            let mut eff = Vec::new();
            let _ = sim
                .nodes
                .get_mut(&other)
                .unwrap()
                .core
                .as_mut()
                .unwrap()
                .start_transfer_leadership(Some(leader), now, &mut eff);
            sim.process_effects(other, eff);
            transfer_requested = true;
        }
    }
    assert!(
        reelected,
        "leader {leader} was not re-elected in a higher term"
    );
    let term2 = sim.core(leader).current_term();
    // Unblock `other <-> held_peer` (keeping `leader <-> held_peer` blocked) so `held_peer`
    // learns `term2` from `other` via a denied pre-vote/vote.
    sim.blocked.remove(&(other, held_peer));
    sim.blocked.remove(&(held_peer, other));
    for _ in 0..1_000 {
        sim.step_ms(1);
        if sim.core(held_peer).current_term() >= term2 {
            break;
        }
    }
    assert_eq!(
        sim.core(held_peer).current_term(),
        term2,
        "held_peer should learn term2 from other"
    );
    // Keep `leader` strictly re-elected at `term2`.
    assert!(sim.core(leader).is_leader() && sim.core(leader).current_term() == term2);

    // Now isolate `leader` from `other` too and start a ReadIndex round in `term2`.
    sim.block_both(leader, other);
    let read_req_id = sim.issue_read_index_on_leader(leader);
    assert!(sim.pending_read_min_index.contains_key(&read_req_id));
    // Clear any in-flight term-2 RPCs from `leader` so ONLY the stale rejection can reach it.
    sim.net.retain(|m| m.from != leader && m.to != leader);

    // Deliver the held term-1 AppendEntries to `held_peer` (now at term2) -> produces a
    // stale-term rejection stamped `term2`. Unblock `held_peer -> leader` only for that reply.
    let mut effects = Vec::new();
    let held_now = sim.local_ms(held_peer);
    sim.nodes
        .get_mut(&held_peer)
        .unwrap()
        .core
        .as_mut()
        .unwrap()
        .handle_rpc(held_msg.rpc, held_now, &mut effects);
    let rejection = effects
        .into_iter()
        .find_map(|e| match e {
            RaftEffect::SendRpc { to, rpc } if to == leader => Some(rpc),
            _ => None,
        })
        .expect("held_peer must emit a stale-term rejection");
    assert!(matches!(
        rejection,
        RaftRpc::AppendEntriesResp {
            term,
            success: false,
            read_ctx: 0,
            ..
        } if term == term2
    ));

    // Deliver the stale rejection repeatedly across a check-quorum window and assert:
    // 1. The pending ReadIndex stays pending (never confirmed).
    // 2. The isolated leader still steps down within one check-quorum period.
    let timeout = sim.nodes[&leader].core_cfg.check_quorum_timeout_ms;
    let mut stepped_down_at = None;
    for elapsed in 1..=(timeout + 50) {
        if elapsed == 60 || elapsed == 120 || elapsed == 180 {
            let mut l_eff = Vec::new();
            let l_now = sim.local_ms(leader);
            sim.nodes
                .get_mut(&leader)
                .unwrap()
                .core
                .as_mut()
                .unwrap()
                .handle_rpc(rejection.clone(), l_now, &mut l_eff);
            sim.process_effects(leader, l_eff);
            assert!(
                sim.pending_read_min_index.contains_key(&read_req_id),
                "stale-term rejection must not confirm pending ReadIndex round"
            );
        }
        sim.step_ms(1);
        if !sim.core(leader).is_leader() {
            stepped_down_at = Some(elapsed);
            break;
        }
    }
    assert!(
        stepped_down_at.is_some_and(|e| e <= timeout + 20),
        "stale-term rejections extended isolated leader past check_quorum_timeout_ms ({timeout} ms): stepped_down_at={stepped_down_at:?}"
    );
}

/// Raft §3.10 leadership transfer (issue #426):
/// - Revokes the old leader's lease immediately BEFORE `TimeoutNow` leaves the node so
///   Lease Safety holds even with `lease_reads = true` and ±10% clock skew.
/// - Rejects new proposals while transferring; resumes them if aborted after timeout.
/// - Catches up a lagging target before sending `TimeoutNow`, and completes well below an
///   election timeout even while voters hold an active leader lease.
#[test]
fn dst_leadership_transfer_catches_up_preserves_lease_safety_and_aborts_cleanly() {
    for seed in 0u64..40 {
        let mut sim = Simulator::new(50_000 + seed, quiet_scenario());
        for id in 1..=3 {
            let node = sim.nodes.get_mut(&id).unwrap();
            node.core_cfg.pre_vote = true;
            node.core_cfg.check_quorum = true;
            node.core_cfg.lease_reads = true;
            node.core_cfg.election_timeout_min_ms = 400;
            node.core_cfg.election_timeout_max_ms = 600;
            node.core_cfg.heartbeat_interval_ms = 20;
            node.core_cfg.lease_margin_ms = 50;
            sim.crash_node(id);
            sim.restart_node(id);
        }
        let leader = sim.run_until_leader();
        let followers: Vec<NodeId> = [1, 2, 3].into_iter().filter(|&id| id != leader).collect();
        let (target, other) = (followers[0], followers[1]);
        if seed % 2 == 1 {
            sim.set_clock_rate(leader, 900);
            sim.set_clock_rate(target, 1100);
        }

        // Settle leader lease on the initial leader.
        let settle_idx = sim.propose_on(leader, b"settle");
        for _ in 0..400 {
            sim.step_ms(1);
            if sim.core(leader).applied_index() >= settle_idx && sim.holds_lease(leader) {
                break;
            }
        }
        assert!(
            sim.holds_lease(leader),
            "seed {seed}: leader should hold lease"
        );

        // Partition target briefly and propose so target lags behind the leader's log.
        sim.block_both(leader, target);
        let lag_idx = sim.propose_on(leader, b"catchup-me");
        for _ in 0..100 {
            sim.step_ms(1);
            if sim.core(leader).commit_index() >= lag_idx {
                break;
            }
        }
        assert!(sim.core(target).last_log_index() < lag_idx);

        // Unblock target and start transfer while voters still have a fresh leader lease.
        sim.blocked.remove(&(leader, target));
        sim.blocked.remove(&(target, leader));
        let start_now = sim.now_ms;
        let old_term = sim.core(leader).current_term();
        let mut effects = Vec::new();
        let local_now = sim.local_ms(leader);
        let chosen = sim
            .nodes
            .get_mut(&leader)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .start_transfer_leadership(Some(target), local_now, &mut effects)
            .expect("start transfer");
        assert_eq!(chosen, target);
        // Lease MUST end immediately, before TimeoutNow or AppendEntries are even sent.
        assert!(
            !sim.holds_lease(leader),
            "seed {seed}: old leader must drop its lease immediately on transfer start"
        );
        // Proposals MUST be refused while transferring.
        let mut dummy = Vec::new();
        let paused = sim
            .nodes
            .get_mut(&leader)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .propose_batch(vec![b"blocked".to_vec()], None, local_now, &mut dummy);
        assert!(matches!(paused, Err(RaftError::NotLeader { .. })));

        sim.process_effects(leader, effects);

        // Target must catch up and become leader well below the 400 ms election timeout.
        let mut elected = false;
        for _ in 0..200 {
            sim.step_ms(1);
            // Lease safety: old leader never holds a lease once transfer starts.
            assert!(!sim.holds_lease(leader));
            if sim.core(target).is_leader() && sim.core(target).current_term() > old_term {
                elected = true;
                break;
            }
        }
        assert!(
            elected,
            "seed {seed}: target {target} did not take over within 200 ms (elapsed {} ms)",
            sim.now_ms - start_now
        );

        // New leader commits cleanly, then test timeout + abort against a partitioned node.
        let post_idx = sim.propose_on(target, b"after-transfer");
        for _ in 0..200 {
            sim.step_ms(1);
            if sim.core(target).commit_index() >= post_idx {
                break;
            }
        }
        assert!(sim.core(target).commit_index() >= post_idx);

        sim.block_both(target, other);
        let mut eff2 = Vec::new();
        let t_now = sim.local_ms(target);
        sim.nodes
            .get_mut(&target)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .start_transfer_leadership(Some(other), t_now, &mut eff2)
            .expect("start partitioned transfer");
        sim.process_effects(target, eff2);
        for _ in 0..50 {
            sim.step_ms(1);
        }
        // Abort transfer -> target resumes accepting proposals.
        sim.nodes
            .get_mut(&target)
            .and_then(|n| n.core.as_mut())
            .unwrap()
            .abort_transfer_leadership();
        let resumed_idx = sim.propose_on(target, b"after-abort");
        for _ in 0..200 {
            sim.step_ms(1);
            if sim.core(target).commit_index() >= resumed_idx {
                break;
            }
        }
        assert!(sim.core(target).commit_index() >= resumed_idx);
    }
}

/// Regression test for Lease Safety across an aborted leadership transfer when a previously
/// emitted `TimeoutNow` is delayed in the network and delivered after `abort_transfer_leadership()`.
#[test]
fn dst_delayed_timeout_now_after_abort_preserves_lease_safety() {
    let mut sim = Simulator::new(50_999, quiet_scenario());
    for id in 1..=3 {
        let node = sim.nodes.get_mut(&id).unwrap();
        node.core_cfg.pre_vote = true;
        node.core_cfg.check_quorum = true;
        node.core_cfg.lease_reads = true;
        node.core_cfg.election_timeout_min_ms = 400;
        node.core_cfg.election_timeout_max_ms = 600;
        node.core_cfg.heartbeat_interval_ms = 20;
        node.core_cfg.lease_margin_ms = 50;
        sim.crash_node(id);
        sim.restart_node(id);
    }
    let leader = sim.run_until_leader();
    let followers: Vec<NodeId> = [1, 2, 3].into_iter().filter(|&id| id != leader).collect();
    let target = followers[0];

    // Establish leader lease and ensure target is caught up.
    let settle_idx = sim.propose_on(leader, b"settle");
    for _ in 0..400 {
        sim.step_ms(1);
        if sim.core(leader).applied_index() >= settle_idx
            && sim.core(target).last_log_index() >= settle_idx
            && sim.holds_lease(leader)
        {
            break;
        }
    }
    assert!(sim.holds_lease(leader), "leader should hold initial lease");

    // Start transfer so leader emits TimeoutNow, but intercept and hold the TimeoutNow RPC
    // to simulate an arbitrary network delay until AFTER abort_transfer_leadership().
    let old_term = sim.core(leader).current_term();
    let mut effects = Vec::new();
    let local_now = sim.local_ms(leader);
    sim.nodes
        .get_mut(&leader)
        .and_then(|n| n.core.as_mut())
        .unwrap()
        .start_transfer_leadership(Some(target), local_now, &mut effects)
        .expect("start transfer");

    let mut held_timeout_now = None;
    let mut rest = Vec::new();
    for eff in effects {
        match eff {
            RaftEffect::SendRpc {
                to,
                rpc: rpc @ RaftRpc::TimeoutNow { .. },
            } if to == target => {
                held_timeout_now = Some(rpc);
            }
            other => rest.push(other),
        }
    }
    let delayed_rpc = held_timeout_now.expect("caught-up target should receive TimeoutNow");
    sim.process_effects(leader, rest);

    // Abort transfer before the delayed TimeoutNow arrives, then let heartbeats flow so the
    // leader would otherwise re-establish a term-T lease.
    sim.nodes
        .get_mut(&leader)
        .and_then(|n| n.core.as_mut())
        .unwrap()
        .abort_transfer_leadership();
    for _ in 0..80 {
        sim.step_ms(1);
        assert!(
            !sim.holds_lease(leader),
            "leader must not regain a term-T lease after TimeoutNow was emitted"
        );
    }

    // Leader can still accept proposals and serve ReadIndex after abort.
    let post_abort = sim.propose_on(leader, b"still-writable");
    for _ in 0..100 {
        sim.step_ms(1);
        assert!(!sim.holds_lease(leader));
        if sim.core(leader).commit_index() >= post_abort {
            break;
        }
    }
    assert!(sim.core(leader).commit_index() >= post_abort);

    // Now deliver the delayed TimeoutNow to `target` while blocking leader <-> target so
    // `target` can win term T+1 via the third node before the old leader hears about term T+1.
    sim.block_both(leader, target);
    let mut target_effects = Vec::new();
    let target_now = sim.local_ms(target);
    sim.nodes
        .get_mut(&target)
        .and_then(|n| n.core.as_mut())
        .unwrap()
        .handle_rpc(delayed_rpc, target_now, &mut target_effects);
    sim.process_effects(target, target_effects);

    let mut target_elected = false;
    for _ in 0..200 {
        sim.step_ms(1);
        if sim.core(target).is_leader() && sim.core(target).current_term() > old_term {
            // Lease Safety invariant: at the moment target leads term T+1, the old leader
            // (still in term T, partitioned from target) MUST NOT hold a lease.
            assert!(
                !sim.holds_lease(leader),
                "Lease Safety violated: old leader held term-T lease while target led term T+1"
            );
            target_elected = true;
            break;
        }
    }
    assert!(
        target_elected,
        "delayed TimeoutNow should still allow target to elect in term T+1"
    );
}
