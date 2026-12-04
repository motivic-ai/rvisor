use std::collections::HashSet;

use rvisor_protocol::LeaderTerm;

use super::{PeerProgress, RaftCore, RaftEffect, RaftError, Role};
use crate::raft::wire::{
    ClusterConfig, ConfChange, EntryKind, LogEntry, MAX_PROPOSAL_BYTES, NodeId,
};

impl RaftCore {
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

    pub(super) fn apply_config_immediately(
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

    pub(super) fn rebuild_effective_config(&mut self) {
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
}
