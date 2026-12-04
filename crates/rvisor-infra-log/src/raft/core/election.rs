use rvisor_protocol::LeaderTerm;

use super::{AutoTransfer, HardState, PeerProgress, RaftCore, RaftEffect, RaftError, Role};
use crate::raft::wire::{EntryKind, LogEntry, NodeId, RaftRpc};

impl RaftCore {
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
    pub(super) fn maybe_auto_transfer_leadership(
        &mut self,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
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

    pub(in crate::raft) fn peer_stopped(&self, target: NodeId) -> bool {
        self.peers.get(&target).is_some_and(|p| p.stopped)
    }

    pub(super) fn maybe_send_timeout_now(
        &mut self,
        target: NodeId,
        effects: &mut Vec<RaftEffect>,
    ) -> bool {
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

    pub(super) fn on_pre_vote(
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

    pub(super) fn on_pre_vote_resp(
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
    pub(super) fn on_request_vote(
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

    pub(super) fn on_request_vote_resp(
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

    pub(super) fn on_timeout_now(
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

    pub(super) fn start_pre_vote(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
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

    pub(super) fn start_election(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
        self.start_election_inner(false, now_ms, effects);
    }

    pub(super) fn start_election_inner(
        &mut self,
        force: bool,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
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

    pub(super) fn become_leader(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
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

    pub(super) fn step_down_for_higher_term(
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

    pub(super) fn become_follower(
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
}
