use std::collections::VecDeque;

use rvisor_infra_log::raft::{
    ConfChange, EntryKind, LogEntry, NodeId, PersistAck, RaftCore, RaftCoreConfig, RaftEffect,
    RaftRpc, RecoveredState,
};
use rvisor_protocol::LeaderTerm;

use super::{InFlightRpc, SimDisk, SimNode, SimSm, Simulator, node_addr};

impl Simulator {
    pub(crate) fn process_effects(&mut self, from: NodeId, effects: Vec<RaftEffect>) {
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

    pub(crate) fn record_committed_entry(&mut self, entry: &LogEntry) {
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

    pub(crate) fn advance_truth_sm(&mut self, up_to: u64) {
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

    pub(crate) fn deliver_ready_wal(&mut self) {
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

    pub(crate) fn deliver_ready_net(&mut self) {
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

    pub(crate) fn tick_all(&mut self) {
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

    pub(crate) fn run(mut self) {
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
