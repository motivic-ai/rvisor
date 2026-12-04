use std::sync::Arc;

use rvisor_protocol::LeaderTerm;

use super::{HardState, PendingSnapshot, RaftCore, RaftEffect, RaftError, Role, Snapshot};
use crate::raft::wire::{
    ClusterConfig, EntryKind, LogEntry, MAX_TOTAL_SNAPSHOT_BYTES, NodeId, RaftRpc,
};

impl RaftCore {
    pub(in crate::raft) fn on_snapshot_restored(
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_install_snapshot(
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
    pub(super) fn on_install_snapshot_resp(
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
}
