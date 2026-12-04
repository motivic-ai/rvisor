use rvisor_infra_log::raft::{NodeId, Role};

use super::Simulator;

impl Simulator {
    /// Assert ALL 5 Raft safety invariants across every live node.
    pub(crate) fn assert_invariants(&mut self) {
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
}
