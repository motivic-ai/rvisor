use std::collections::VecDeque;

use rvisor_protocol::LeaderTerm;

use super::{
    HardState, MAX_INFLIGHT_RPCS, PROBE_MAX_ENTRIES, PendingRead, REPLICATE_MAX_ENTRIES, RaftCore,
    RaftEffect, RaftError, Role,
};
use crate::raft::wire::{
    EntryKind, LogEntry, MAX_APPEND_ENTRIES_BYTES, MAX_PROPOSAL_BYTES, NodeId, RaftRpc,
};

impl RaftCore {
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_append_entries(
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
    pub(super) fn on_append_entries_resp(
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

    pub(super) fn broadcast_new_entries(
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

    pub(super) fn next_read_ctx(&mut self, now_ms: u64) -> u64 {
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

    pub(super) fn send_heartbeats_or_retries(
        &mut self,
        now_ms: u64,
        effects: &mut Vec<RaftEffect>,
    ) {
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

    pub(super) fn send_read_heartbeat(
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

    pub(super) fn send_to_peer(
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

    pub(super) fn advance_commit(&mut self, now_ms: u64, effects: &mut Vec<RaftEffect>) {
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

    pub(super) fn emit_committed_applies(&mut self, effects: &mut Vec<RaftEffect>) {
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

    pub(super) fn update_read_confirmations(&mut self, effects: &mut Vec<RaftEffect>) {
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

    pub(super) fn maybe_complete_reads(&mut self, effects: &mut Vec<RaftEffect>) {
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

    pub(super) fn fail_pending_reads(&mut self, effects: &mut Vec<RaftEffect>) {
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
}
