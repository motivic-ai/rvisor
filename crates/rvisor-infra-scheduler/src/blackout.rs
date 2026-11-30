//! Cross-region blackout failover coordinator for `rvisor-infra-scheduler`.
//!
//! Consumes replicated [`RegionStatusEvent`] updates from `rvisor-infra-membership`
//! and 80-bit region-tagged [`JobId`]s from `rvisor-protocol` to:
//! - Cordon new placements whenever a region leaves [`RegionState::Healthy`]
//!   (`Degraded`, `Blackout`, or `Recovering`).
//! - Suppress premature failover during transient [`RegionState::Degraded`] flaps.
//! - Produce deterministic [`BlackoutPlan`]s once a region enters [`RegionState::Blackout`],
//!   enforcing tier, preemption outcome, durable-snapshot, and `sensitive` isolation rules
//!   across healthy peers in the same [`ReplicationGroup`].

use std::collections::HashMap;
use std::fmt;

use rvisor_infra_membership::{
    MembershipEvent, RegionState, RegionStatusEvent, RegionStatusRecord,
};
use rvisor_protocol::{Digest, JobId, JobTier, PreemptionOutcome};

/// Configuration for a single region participating in a [`ReplicationGroup`].
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct RegionPeerConfig {
    /// Numeric region identifier matching [`JobId::region_id`] (`0..=63` for 80-bit JobIds).
    pub region_id: u16,
    /// Canonical region name matching [`RegionStatusEvent::region_id`] (e.g. `"us-east-1"`).
    pub region_name: String,
    /// Whether this peer region is permitted to absorb `sensitive` (isolated NUMA-pool) failovers.
    pub allow_sensitive_failover: bool,
}

/// Set of peer regions that replicate snapshots and can absorb failover placements for one another.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicationGroup {
    pub group_id: String,
    pub members: Vec<RegionPeerConfig>,
}

/// Configuration validation error returned by [`RegionBlackoutCoordinator::new`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlackoutConfigError {
    /// A numeric `region_id` appeared more than once across the configured replication groups.
    DuplicateRegionId(u16),
    /// A `region_name` appeared more than once across the configured replication groups.
    DuplicateRegionName(String),
    /// A region entry had an empty `region_name`.
    EmptyRegionName { region_id: u16 },
}

impl fmt::Display for BlackoutConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateRegionId(id) => {
                write!(f, "duplicate region_id {id} in blackout replication groups")
            }
            Self::DuplicateRegionName(name) => {
                write!(
                    f,
                    "duplicate region_name '{name}' in blackout replication groups"
                )
            }
            Self::EmptyRegionName { region_id } => {
                write!(f, "region_id {region_id} has an empty region_name")
            }
        }
    }
}

impl std::error::Error for BlackoutConfigError {}

/// Snapshot of a running job evaluated during a confirmed region blackout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlackoutJobSpec {
    pub job_id: JobId,
    pub tier: JobTier,
    pub preemption_outcome: PreemptionOutcome,
    pub sensitive: bool,
    pub has_durable_snapshot: bool,
    pub last_manifest_digest: Option<Digest>,
}

/// Reason a job is held in its home region rather than rescheduled during a blackout.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum BlackoutHoldReason {
    /// On-demand jobs never silently roll back from an older replicated snapshot.
    OnDemandNoRollback,
    /// Healthy peers exist, but none permit `sensitive` failovers.
    SensitiveIsolated,
    /// Job lacks a durable replicated snapshot manifest to resume from.
    NoDurableSnapshot,
    /// No healthy peer region is available in the job's replication group.
    NoHealthyPeer,
}

/// Action planned for a single job when its home region enters [`RegionState::Blackout`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum BlackoutAction {
    /// Resume the job from its latest durable snapshot in a healthy peer region.
    RescheduleToPeer {
        job_id: JobId,
        from_region_id: u16,
        target_region_id: u16,
        manifest_digest: Digest,
    },
    /// Keep the job held in its blacked-out region until recovery or operator intervention.
    HoldInRegionBlackout {
        job_id: JobId,
        region_id: u16,
        reason: BlackoutHoldReason,
    },
    /// Terminate the job immediately on blackout (reclaimable tier with `Terminate` outcome).
    TerminateOnBlackout { job_id: JobId, region_id: u16 },
}

/// Deterministic failover plan produced for a region blackout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlackoutPlan {
    pub region_id: u16,
    pub actions: Vec<BlackoutAction>,
    pub rescheduled_count: usize,
    pub held_count: usize,
    pub terminated_count: usize,
}

impl BlackoutPlan {
    /// Construct an empty plan for `region_id`.
    pub const fn empty(region_id: u16) -> Self {
        Self {
            region_id,
            actions: Vec::new(),
            rescheduled_count: 0,
            held_count: 0,
            terminated_count: 0,
        }
    }

    /// Returns `true` if the plan contains no actions.
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
}

/// Cumulative counters tracked by [`RegionBlackoutCoordinator`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct BlackoutStats {
    pub events_applied: u64,
    pub blackouts_entered: u64,
    pub recoveries_completed: u64,
    pub jobs_rescheduled: u64,
    pub jobs_held: u64,
    pub jobs_terminated: u64,
}

/// Tracks replicated region health states and plans cross-region failovers on blackout.
#[derive(Clone, Debug)]
pub struct RegionBlackoutCoordinator {
    groups: Vec<ReplicationGroup>,
    region_to_group: HashMap<u16, usize>,
    name_to_id: HashMap<String, u16>,
    id_to_name: HashMap<u16, String>,
    region_states: HashMap<u16, RegionState>,
    region_epochs: HashMap<u16, u64>,
    stats: BlackoutStats,
}

impl RegionBlackoutCoordinator {
    /// Build a coordinator from a set of [`ReplicationGroup`]s.
    ///
    /// Validates that every `region_id` and `region_name` is unique across all groups and that
    /// no `region_name` is empty. All configured regions start in [`RegionState::Healthy`] until
    /// updated by membership events or snapshots.
    pub fn new(groups: Vec<ReplicationGroup>) -> Result<Self, BlackoutConfigError> {
        let mut region_to_group = HashMap::new();
        let mut name_to_id = HashMap::new();
        let mut id_to_name = HashMap::new();
        let mut region_states = HashMap::new();

        for (group_idx, group) in groups.iter().enumerate() {
            for member in &group.members {
                if member.region_name.is_empty() {
                    return Err(BlackoutConfigError::EmptyRegionName {
                        region_id: member.region_id,
                    });
                }
                if region_to_group
                    .insert(member.region_id, group_idx)
                    .is_some()
                {
                    return Err(BlackoutConfigError::DuplicateRegionId(member.region_id));
                }
                if name_to_id
                    .insert(member.region_name.clone(), member.region_id)
                    .is_some()
                {
                    return Err(BlackoutConfigError::DuplicateRegionName(
                        member.region_name.clone(),
                    ));
                }
                id_to_name.insert(member.region_id, member.region_name.clone());
                region_states.insert(member.region_id, RegionState::Healthy);
            }
        }

        Ok(Self {
            groups,
            region_to_group,
            name_to_id,
            id_to_name,
            region_states,
            region_epochs: HashMap::new(),
            stats: BlackoutStats::default(),
        })
    }

    /// Resolve a membership region identifier string to its configured numeric `region_id`.
    ///
    /// Matches by canonical `region_name` first and falls back to parsing a numeric `u16` string
    /// if it corresponds to a configured `region_id`.
    fn resolve_region_id(&self, region_key: &str) -> Option<u16> {
        if let Some(&id) = self.name_to_id.get(region_key) {
            return Some(id);
        }
        region_key
            .parse::<u16>()
            .ok()
            .filter(|id| self.region_to_group.contains_key(id))
    }

    /// Apply a [`RegionStatusEvent`] emitted by `rvisor-infra-membership`.
    ///
    /// Enforces monotonic epoch fencing per region so stale or replayed events cannot regress
    /// region state. Returns `true` if the event matched a configured region and was applied.
    pub fn apply_event(&mut self, event: &RegionStatusEvent) -> bool {
        let Some(region_id) = self.resolve_region_id(&event.region_id) else {
            return false;
        };
        self.apply_transition(region_id, event.state, event.epoch)
    }

    /// Apply a replicated [`RegionStatusRecord`] snapshot (e.g. from `list_region_statuses`).
    ///
    /// Enforces the same monotonic epoch fencing as [`Self::apply_event`].
    pub fn apply_record(&mut self, record: &RegionStatusRecord) -> bool {
        let Some(region_id) = self.resolve_region_id(&record.region_id) else {
            return false;
        };
        self.apply_transition(region_id, record.state, record.epoch)
    }

    /// Convenience helper that applies [`MembershipEvent::RegionStatusChanged`] and ignores
    /// unrelated membership events.
    pub fn apply_membership_event(&mut self, event: &MembershipEvent) -> bool {
        match event {
            MembershipEvent::RegionStatusChanged(region_event) => self.apply_event(region_event),
            _ => false,
        }
    }

    fn apply_transition(&mut self, region_id: u16, next_state: RegionState, epoch: u64) -> bool {
        if epoch > 0 {
            if let Some(&last_epoch) = self.region_epochs.get(&region_id)
                && epoch <= last_epoch
            {
                return false;
            }
            self.region_epochs.insert(region_id, epoch);
        }

        let prev_state = self
            .region_states
            .insert(region_id, next_state)
            .unwrap_or(RegionState::Healthy);

        self.stats.events_applied += 1;
        if prev_state != RegionState::Blackout && next_state == RegionState::Blackout {
            self.stats.blackouts_entered += 1;
        }
        if prev_state == RegionState::Recovering && next_state == RegionState::Healthy {
            self.stats.recoveries_completed += 1;
        }

        true
    }

    /// Return the current tracked [`RegionState`] for `region_id`.
    ///
    /// Unconfigured region IDs default to [`RegionState::Healthy`].
    pub fn region_state(&self, region_id: u16) -> RegionState {
        self.region_states
            .get(&region_id)
            .copied()
            .unwrap_or(RegionState::Healthy)
    }

    /// Look up the configured numeric `region_id` for a canonical `region_name`.
    pub fn region_id_by_name(&self, region_name: &str) -> Option<u16> {
        self.name_to_id.get(region_name).copied()
    }

    /// Look up the configured canonical `region_name` for a numeric `region_id`.
    pub fn region_name(&self, region_id: u16) -> Option<&str> {
        self.id_to_name.get(&region_id).map(String::as_str)
    }

    /// Returns `true` ONLY when `region_id` is configured and in [`RegionState::Healthy`].
    ///
    /// Regions in [`RegionState::Degraded`], [`RegionState::Blackout`], or
    /// [`RegionState::Recovering`] are cordoned and stop admitting new placements until they
    /// return to [`RegionState::Healthy`].
    pub fn is_admitting_new_placements(&self, region_id: u16) -> bool {
        self.region_states.get(&region_id).copied() == Some(RegionState::Healthy)
    }

    /// Return all peer regions in the same [`ReplicationGroup`] as `region_id` whose current
    /// state is [`RegionState::Healthy`], sorted deterministically by ascending `region_id`.
    pub fn healthy_peers(&self, region_id: u16) -> Vec<&RegionPeerConfig> {
        let Some(&group_idx) = self.region_to_group.get(&region_id) else {
            return Vec::new();
        };

        let mut peers: Vec<&RegionPeerConfig> = self.groups[group_idx]
            .members
            .iter()
            .filter(|peer| {
                peer.region_id != region_id
                    && self.region_states.get(&peer.region_id).copied()
                        == Some(RegionState::Healthy)
            })
            .collect();
        peers.sort_by_key(|peer| peer.region_id);
        peers
    }

    /// Build a deterministic [`BlackoutPlan`] for `jobs` belonging to `region_id`.
    ///
    /// - If `region_id` is not currently in [`RegionState::Blackout`] (e.g. `Healthy`,
    ///   `Degraded`, or `Recovering`), returns an empty [`BlackoutPlan`] so transient flaps
    ///   never trigger premature failover.
    /// - Jobs whose `job_id.region_id()` does not match `region_id` are ignored.
    /// - Eligible `Spot`/`Batch` jobs are distributed deterministically round-robin across
    ///   sorted healthy peers in the same [`ReplicationGroup`].
    pub fn plan_blackout(&mut self, region_id: u16, jobs: &[BlackoutJobSpec]) -> BlackoutPlan {
        if self.region_states.get(&region_id).copied() != Some(RegionState::Blackout) {
            return BlackoutPlan::empty(region_id);
        }

        let healthy: Vec<(u16, bool)> = self
            .healthy_peers(region_id)
            .into_iter()
            .map(|peer| (peer.region_id, peer.allow_sensitive_failover))
            .collect();
        let general_peer_ids: Vec<u16> = healthy.iter().map(|&(id, _)| id).collect();
        let sensitive_peer_ids: Vec<u16> = healthy
            .iter()
            .filter_map(|&(id, allow_sensitive)| allow_sensitive.then_some(id))
            .collect();

        let mut plan = BlackoutPlan::empty(region_id);
        let mut rr_general = 0usize;
        let mut rr_sensitive = 0usize;

        for job in jobs {
            if u16::from(job.job_id.region_id()) != region_id {
                continue;
            }

            let action = match job.tier {
                JobTier::OnDemand => BlackoutAction::HoldInRegionBlackout {
                    job_id: job.job_id,
                    region_id,
                    reason: BlackoutHoldReason::OnDemandNoRollback,
                },
                JobTier::Spot | JobTier::Batch => match job.preemption_outcome {
                    PreemptionOutcome::Terminate => BlackoutAction::TerminateOnBlackout {
                        job_id: job.job_id,
                        region_id,
                    },
                    PreemptionOutcome::Move | PreemptionOutcome::Stop => {
                        let manifest_digest = if job.has_durable_snapshot {
                            job.last_manifest_digest
                        } else {
                            None
                        };

                        match manifest_digest {
                            None => BlackoutAction::HoldInRegionBlackout {
                                job_id: job.job_id,
                                region_id,
                                reason: BlackoutHoldReason::NoDurableSnapshot,
                            },
                            Some(digest) => {
                                if general_peer_ids.is_empty() {
                                    BlackoutAction::HoldInRegionBlackout {
                                        job_id: job.job_id,
                                        region_id,
                                        reason: BlackoutHoldReason::NoHealthyPeer,
                                    }
                                } else if job.sensitive {
                                    if sensitive_peer_ids.is_empty() {
                                        BlackoutAction::HoldInRegionBlackout {
                                            job_id: job.job_id,
                                            region_id,
                                            reason: BlackoutHoldReason::SensitiveIsolated,
                                        }
                                    } else {
                                        let target_region_id = sensitive_peer_ids
                                            [rr_sensitive % sensitive_peer_ids.len()];
                                        rr_sensitive += 1;
                                        BlackoutAction::RescheduleToPeer {
                                            job_id: job.job_id,
                                            from_region_id: region_id,
                                            target_region_id,
                                            manifest_digest: digest,
                                        }
                                    }
                                } else {
                                    let target_region_id =
                                        general_peer_ids[rr_general % general_peer_ids.len()];
                                    rr_general += 1;
                                    BlackoutAction::RescheduleToPeer {
                                        job_id: job.job_id,
                                        from_region_id: region_id,
                                        target_region_id,
                                        manifest_digest: digest,
                                    }
                                }
                            }
                        }
                    }
                },
            };

            match action {
                BlackoutAction::RescheduleToPeer { .. } => {
                    plan.rescheduled_count += 1;
                    self.stats.jobs_rescheduled += 1;
                }
                BlackoutAction::HoldInRegionBlackout { .. } => {
                    plan.held_count += 1;
                    self.stats.jobs_held += 1;
                }
                BlackoutAction::TerminateOnBlackout { .. } => {
                    plan.terminated_count += 1;
                    self.stats.jobs_terminated += 1;
                }
            }
            plan.actions.push(action);
        }

        plan
    }

    /// Return a snapshot of cumulative blackout coordination counters.
    pub const fn stats(&self) -> BlackoutStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(region_id: u16, region_name: &str, allow_sensitive_failover: bool) -> RegionPeerConfig {
        RegionPeerConfig {
            region_id,
            region_name: region_name.to_owned(),
            allow_sensitive_failover,
        }
    }

    #[test]
    fn validates_duplicate_region_id_and_name() {
        let dup_id = RegionBlackoutCoordinator::new(vec![
            ReplicationGroup {
                group_id: "g1".into(),
                members: vec![peer(1, "us-east-1", false)],
            },
            ReplicationGroup {
                group_id: "g2".into(),
                members: vec![peer(1, "us-west-2", false)],
            },
        ]);
        assert_eq!(
            dup_id.unwrap_err(),
            BlackoutConfigError::DuplicateRegionId(1)
        );

        let dup_name = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
            group_id: "g1".into(),
            members: vec![peer(1, "us-east-1", false), peer(2, "us-east-1", true)],
        }]);
        assert_eq!(
            dup_name.unwrap_err(),
            BlackoutConfigError::DuplicateRegionName("us-east-1".into())
        );

        let empty_name = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
            group_id: "g1".into(),
            members: vec![peer(1, "", false)],
        }]);
        assert_eq!(
            empty_name.unwrap_err(),
            BlackoutConfigError::EmptyRegionName { region_id: 1 }
        );
    }

    #[test]
    fn epoch_fencing_ignores_stale_and_unknown_events() {
        let mut coord = RegionBlackoutCoordinator::new(vec![ReplicationGroup {
            group_id: "na".into(),
            members: vec![peer(1, "us-east-1", false), peer(2, "us-west-2", true)],
        }])
        .unwrap();

        // Unknown region ignored.
        assert!(!coord.apply_event(&RegionStatusEvent {
            region_id: "ap-south-1".into(),
            previous_state: None,
            state: RegionState::Blackout,
            epoch: 1,
            updated_at_unix_ms: 100,
            reason: "unknown".into(),
        }));
        assert_eq!(coord.stats().events_applied, 0);

        // Apply epoch 2 Blackout.
        assert!(coord.apply_event(&RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: Some(RegionState::Degraded),
            state: RegionState::Blackout,
            epoch: 2,
            updated_at_unix_ms: 200,
            reason: "outage".into(),
        }));
        assert_eq!(coord.region_state(1), RegionState::Blackout);
        assert_eq!(coord.stats().blackouts_entered, 1);

        // Stale epoch 1 and duplicate epoch 2 ignored.
        assert!(!coord.apply_event(&RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: None,
            state: RegionState::Healthy,
            epoch: 1,
            updated_at_unix_ms: 150,
            reason: "stale".into(),
        }));
        assert!(!coord.apply_event(&RegionStatusEvent {
            region_id: "us-east-1".into(),
            previous_state: Some(RegionState::Degraded),
            state: RegionState::Degraded,
            epoch: 2,
            updated_at_unix_ms: 200,
            reason: "dup".into(),
        }));
        assert_eq!(coord.region_state(1), RegionState::Blackout);
        assert_eq!(coord.stats().events_applied, 1);

        // Numeric string fallback also resolves configured region_id.
        assert!(coord.apply_event(&RegionStatusEvent {
            region_id: "1".into(),
            previous_state: Some(RegionState::Blackout),
            state: RegionState::Recovering,
            epoch: 3,
            updated_at_unix_ms: 300,
            reason: "recovering".into(),
        }));
        assert_eq!(coord.region_state(1), RegionState::Recovering);
        assert_eq!(coord.stats().events_applied, 2);
    }

    #[test]
    fn healthy_peers_sorted_and_filtered_by_group() {
        let mut coord = RegionBlackoutCoordinator::new(vec![
            ReplicationGroup {
                group_id: "na".into(),
                members: vec![
                    peer(3, "us-central-1", false),
                    peer(1, "us-east-1", false),
                    peer(2, "us-west-2", true),
                ],
            },
            ReplicationGroup {
                group_id: "eu".into(),
                members: vec![peer(10, "eu-west-1", false), peer(11, "eu-central-1", true)],
            },
        ])
        .unwrap();

        let peers: Vec<u16> = coord
            .healthy_peers(1)
            .into_iter()
            .map(|p| p.region_id)
            .collect();
        assert_eq!(peers, vec![2, 3]);

        // Degrading region 2 removes it from healthy_peers(1).
        coord.apply_event(&RegionStatusEvent {
            region_id: "us-west-2".into(),
            previous_state: Some(RegionState::Healthy),
            state: RegionState::Degraded,
            epoch: 1,
            updated_at_unix_ms: 100,
            reason: "packet loss".into(),
        });
        let peers_after: Vec<u16> = coord
            .healthy_peers(1)
            .into_iter()
            .map(|p| p.region_id)
            .collect();
        assert_eq!(peers_after, vec![3]);
    }
}
