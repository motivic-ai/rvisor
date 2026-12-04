mod invariants;
mod runner;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use rvisor_infra_log::raft::{
    ClusterConfig, EntryKind, HardState, LogEntry, NodeId, PersistRequest, RaftCore,
    RaftCoreConfig, RaftRpc, RecoveredState, Snapshot,
};
use rvisor_protocol::LeaderTerm;

// --- Deterministic PRNG ---

#[derive(Clone)]
pub(crate) struct SimRng {
    state: u64,
}

impl SimRng {
    pub(crate) fn new(seed: u64) -> Self {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
        if s == 0 {
            s = 0xDEAD_BEEF_CAFE_BABE;
        }
        Self { state: s }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub(crate) fn range(&mut self, max_exclusive: u64) -> u64 {
        if max_exclusive <= 1 {
            return 0;
        }
        self.next_u64() % max_exclusive
    }

    pub(crate) fn chance_pct(&mut self, pct: u64) -> bool {
        pct > 0 && self.range(100) < pct
    }
}

// --- Simulated Deterministic State Machine ---

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SimSm {
    pub(crate) last_applied: u64,
    hash: u64,
    count: u64,
}

impl SimSm {
    pub(crate) fn apply(&mut self, index: u64, term: LeaderTerm, payload: &[u8]) {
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

    pub(crate) fn encode_snapshot(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24);
        out.extend_from_slice(&self.last_applied.to_le_bytes());
        out.extend_from_slice(&self.hash.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out
    }

    pub(crate) fn decode_snapshot(bytes: &[u8]) -> Self {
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
pub(crate) struct SimDisk {
    hard_state: HardState,
    snapshot: Option<Snapshot>,
    entries: Vec<LogEntry>,
    pending_wal: VecDeque<(u64, PersistRequest)>,
}

impl SimDisk {
    pub(crate) fn apply_persist(&mut self, req: &PersistRequest) {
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

    pub(crate) fn recovered(&self) -> RecoveredState {
        RecoveredState {
            hard_state: self.hard_state,
            snapshot: self.snapshot.clone(),
            entries: self.entries.clone(),
        }
    }
}

pub(crate) struct SimNode {
    id: NodeId,
    pub(crate) core: Option<RaftCore>,
    sm: SimSm,
    disk: SimDisk,
    pub(crate) core_cfg: RaftCoreConfig,
    initial_config: ClusterConfig,
    /// This node's clock rate in parts per thousand of simulated real time, and the
    /// `(real, local)` instant it last changed at.
    clock_permille: u64,
    clock_base: (u64, u64),
}

pub(crate) struct InFlightRpc {
    deliver_at_ms: u64,
    pub(crate) from: NodeId,
    pub(crate) to: NodeId,
    pub(crate) rpc: RaftRpc,
}

#[derive(Clone, Copy)]
pub(crate) struct Scenario {
    pub(crate) node_count: usize,
    pub(crate) pre_vote: bool,
    pub(crate) check_quorum: bool,
    pub(crate) drop_pct: u64,
    pub(crate) dup_pct: u64,
    pub(crate) max_net_delay_ms: u64,
    pub(crate) max_wal_delay_ms: u64,
    pub(crate) enable_partitions: bool,
    pub(crate) enable_crashes: bool,
    pub(crate) enable_snapshots: bool,
    pub(crate) enable_reconfig: bool,
    pub(crate) enable_read_index: bool,
    pub(crate) chaos_steps: usize,
}

pub(crate) fn node_addr(id: NodeId) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 20_000 + id as u16)
}

pub(crate) type EntrySnapshot = (LeaderTerm, EntryKind, Vec<u8>);
type LeaderLogHistory = HashMap<(NodeId, LeaderTerm), BTreeMap<u64, EntrySnapshot>>;

pub(crate) struct Simulator {
    pub(crate) seed: u64,
    rng: SimRng,
    pub(crate) now_ms: u64,
    scenario: Scenario,
    pub(crate) nodes: BTreeMap<NodeId, SimNode>,
    pub(crate) blocked: HashMap<(NodeId, NodeId), bool>,
    pub(crate) net: Vec<InFlightRpc>,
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
    pub(crate) committed_truth: BTreeMap<u64, EntrySnapshot>,
    applied_truth: BTreeMap<u64, (LeaderTerm, Vec<u8>)>,
    snapshot_truth: BTreeMap<u64, Vec<u8>>,
    truth_sm: SimSm,
    truth_sm_index: u64,
    max_committed_index: u64,
    pub(crate) pending_read_min_index: HashMap<u64, u64>,
    completed_reads: u64,
    committed_normal_count: u64,
    pub(crate) leadership_lost: Vec<NodeId>,
    pub(crate) disk_stall_until: HashMap<NodeId, u64>,
    pub(crate) disk_stall_pct: u64,
    /// Hold the next `AppendEntriesResp` from `.0` to `.1` in the network `.2` ms longer.
    pub(crate) hold_reply: Option<(NodeId, NodeId, u64)>,
    pub(crate) held_replies: u64,
    durable_checked: u64,
}

impl Simulator {
    pub(crate) fn new(seed: u64, scenario: Scenario) -> Self {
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

    pub(crate) fn step(&mut self) {
        self.step_ms(20);
    }

    pub(crate) fn step_ms(&mut self, ms: u64) {
        self.now_ms += ms;
        self.deliver_ready_wal();
        self.deliver_ready_net();
        self.tick_all();
        self.assert_invariants();
    }

    pub(crate) fn core(&self, id: NodeId) -> &RaftCore {
        self.nodes[&id].core.as_ref().expect("node is up")
    }

    pub(crate) fn run_until_leader(&mut self) -> NodeId {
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

    pub(crate) fn propose_on(&mut self, id: NodeId, payload: &[u8]) -> u64 {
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

    pub(crate) fn block_both(&mut self, a: NodeId, b: NodeId) {
        self.blocked.insert((a, b), true);
        self.blocked.insert((b, a), true);
    }

    /// `id`'s own clock: every `RaftCore` call on a node uses it, so the margin meets drift.
    pub(crate) fn local_ms(&self, id: NodeId) -> u64 {
        self.nodes.get(&id).map_or(self.now_ms, |n| {
            n.clock_base.1 + (self.now_ms - n.clock_base.0) * n.clock_permille / 1000
        })
    }

    pub(crate) fn set_clock_rate(&mut self, id: NodeId, permille: u64) {
        let local = self.local_ms(id);
        let node = self.nodes.get_mut(&id).unwrap();
        node.clock_base = (self.now_ms, local);
        node.clock_permille = permille;
    }

    /// Give every node a clock rate within ±`max_off_permille` of real time.
    pub(crate) fn skew_clocks(&mut self, max_off_permille: u64) {
        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in ids {
            let rate = 1000 - max_off_permille + self.rng.range(2 * max_off_permille + 1);
            self.set_clock_rate(id, rate);
        }
    }

    pub(crate) fn stall_disk(&mut self, id: NodeId, for_ms: u64) {
        self.disk_stall_until.insert(id, self.now_ms + for_ms);
    }

    pub(crate) fn disk_stalled(&self, id: NodeId) -> bool {
        self.disk_stall_until
            .get(&id)
            .is_some_and(|&until| self.now_ms < until)
    }

    pub(crate) fn on_disk(&self, id: NodeId, index: u64, term: LeaderTerm) -> bool {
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

    pub(crate) fn is_blocked(&self, from: NodeId, to: NodeId) -> bool {
        *self.blocked.get(&(from, to)).unwrap_or(&false)
    }

    pub(crate) fn current_leaders(&self) -> Vec<NodeId> {
        self.nodes
            .values()
            .filter_map(|n| n.core.as_ref().and_then(|c| c.is_leader().then_some(n.id)))
            .collect()
    }

    pub(crate) fn propose_on_any_leader(&mut self) -> Option<u64> {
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

    pub(crate) fn issue_read_index_on_leader(&mut self, target: NodeId) -> u64 {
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

    pub(crate) fn crash_node(&mut self, id: NodeId) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.core = None;
            // Unpersisted WAL batches are LOST on hard crash!
            node.disk.pending_wal.clear();
        }
    }

    pub(crate) fn restart_node(&mut self, id: NodeId) {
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

    pub(crate) fn holds_lease(&self, id: NodeId) -> bool {
        self.nodes[&id]
            .core
            .as_ref()
            .and_then(RaftCore::lease_until_ms)
            .is_some_and(|until| self.local_ms(id) < until)
    }
}

pub(crate) fn run_seed_range(start: u64, count: u64, make_scenario: impl Fn(u64) -> Scenario) {
    for seed in start..(start + count) {
        let sim = Simulator::new(seed, make_scenario(seed));
        sim.run();
    }
}

pub(crate) fn quiet_scenario() -> Scenario {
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

pub(crate) fn others(leader: NodeId) -> Vec<NodeId> {
    (1..=3).filter(|&id| id != leader).collect()
}

pub(crate) fn settle(sim: &mut Simulator, leader: NodeId) {
    for _ in 0..50 {
        sim.step();
        if sim.core(leader).commit_index() >= sim.core(leader).last_log_index() {
            return;
        }
    }
    panic!("seed {}: leader {leader} did not catch up", sim.seed);
}
