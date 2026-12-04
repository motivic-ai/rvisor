//! Ordered multi-region placement fallback planner composed over
//! [`RegionBlackoutCoordinator`] and live [`RegionCapacitySnapshot`]s.

use std::collections::{HashMap, HashSet};

use rvisor_infra_membership::{
    MembershipEvent, RegionCapacitySnapshot, RegionSkipReason, RegionState, RegionStatusEvent,
    RegionStatusRecord, WorkerRecord, summarize_region_capacity,
};
use rvisor_protocol::ShardId;

use crate::blackout::{BlackoutConfigError, RegionBlackoutCoordinator, ReplicationGroup};
use crate::region_fallback::policy::{
    FallbackAttempt, FallbackDecision, RegionFallbackStats, RegionPlacementDemand, RegionPreference,
};

/// Pack a `(region_id, local_shard)` pair into an 80-bit-JobId-compatible [`ShardId`]
/// via [`rvisor_protocol::pack_shard_id`].
///
/// Returns `None` if `region_id > MAX_JOB_REGION_ID` (63) or
/// `local_shard > MAX_JOB_LOCAL_SHARD` (1023).
pub fn pack_region_shard_id(region_id: u16, local_shard: u16) -> Option<ShardId> {
    let region_u8 = u8::try_from(region_id).ok()?;
    rvisor_protocol::pack_shard_id(region_u8, local_shard).ok()
}

/// Evaluates ordered multi-region placement preferences against authoritative membership
/// region health, operator cordons, and live regional capacity / GPU inventory.
#[derive(Clone, Debug)]
pub struct MultiRegionFallbackPlanner {
    coordinator: RegionBlackoutCoordinator,
    capacities: HashMap<u16, RegionCapacitySnapshot>,
    cordoned_regions: HashSet<u16>,
    stats: RegionFallbackStats,
}

impl MultiRegionFallbackPlanner {
    /// Construct a new planner from validated [`ReplicationGroup`]s.
    pub fn new(groups: Vec<ReplicationGroup>) -> Result<Self, BlackoutConfigError> {
        Ok(Self::from_coordinator(RegionBlackoutCoordinator::new(
            groups,
        )?))
    }

    /// Construct a planner wrapping an existing [`RegionBlackoutCoordinator`].
    pub fn from_coordinator(coordinator: RegionBlackoutCoordinator) -> Self {
        Self {
            coordinator,
            capacities: HashMap::new(),
            cordoned_regions: HashSet::new(),
            stats: RegionFallbackStats::default(),
        }
    }

    /// Borrow the underlying [`RegionBlackoutCoordinator`].
    pub const fn coordinator(&self) -> &RegionBlackoutCoordinator {
        &self.coordinator
    }

    /// Mutably borrow the underlying [`RegionBlackoutCoordinator`].
    pub fn coordinator_mut(&mut self) -> &mut RegionBlackoutCoordinator {
        &mut self.coordinator
    }

    /// Apply a [`MembershipEvent`], delegating [`MembershipEvent::RegionStatusChanged`] to
    /// [`RegionBlackoutCoordinator`] and synchronizing cached capacity state.
    pub fn apply_membership_event(&mut self, event: &MembershipEvent) -> bool {
        match event {
            MembershipEvent::RegionStatusChanged(region_event) => {
                self.apply_region_event(region_event)
            }
            _ => false,
        }
    }

    /// Apply a replicated [`RegionStatusEvent`] through [`RegionBlackoutCoordinator`] with
    /// monotonic epoch fencing.
    pub fn apply_region_event(&mut self, event: &RegionStatusEvent) -> bool {
        let applied = self.coordinator.apply_event(event);
        if applied {
            self.sync_snapshot_health(&event.region_id, event.state, event.epoch);
        }
        applied
    }

    /// Apply a replicated [`RegionStatusRecord`] through [`RegionBlackoutCoordinator`] with
    /// monotonic epoch fencing.
    pub fn apply_region_status(&mut self, record: &RegionStatusRecord) -> bool {
        let applied = self.coordinator.apply_record(record);
        if applied {
            self.sync_snapshot_health(&record.region_id, record.state, record.epoch);
        }
        applied
    }

    fn sync_snapshot_health(&mut self, region_key: &str, state: RegionState, epoch: u64) {
        let region_id = self
            .coordinator
            .region_id_by_name(region_key)
            .or_else(|| region_key.parse::<u16>().ok());
        if let Some(id) = region_id
            && let Some(snapshot) = self.capacities.get_mut(&id)
        {
            snapshot.state = state;
            if epoch > 0 {
                snapshot.epoch = epoch;
            }
        }
    }

    /// Store or update the live [`RegionCapacitySnapshot`] for a configured region.
    ///
    /// Returns `false` if `snapshot.region_id` is not registered in the coordinator.
    /// The snapshot's `state` is synchronized to the coordinator's authoritative health state.
    pub fn update_region_capacity(&mut self, mut snapshot: RegionCapacitySnapshot) -> bool {
        let Some(region_id) = self.coordinator.region_id_by_name(&snapshot.region_id) else {
            return false;
        };
        snapshot.state = self.coordinator.region_state(region_id);
        if let Some(peer) = self.coordinator.peer_config(region_id) {
            snapshot.allow_sensitive &= peer.allow_sensitive_failover;
        }
        self.capacities.insert(region_id, snapshot);
        true
    }

    /// Summarize live membership [`WorkerRecord`]s for `region_name` and store the resulting
    /// [`RegionCapacitySnapshot`], inheriting `allow_sensitive` from the region's configured
    /// [`crate::RegionPeerConfig::allow_sensitive_failover`].
    ///
    /// Returns `None` if `region_name` is not registered in the coordinator.
    pub fn update_region_capacity_from_workers(
        &mut self,
        region_name: &str,
        workers: &[WorkerRecord],
        now_unix_ms: u64,
    ) -> Option<RegionCapacitySnapshot> {
        let region_id = self.coordinator.region_id_by_name(region_name)?;
        let state = self.coordinator.region_state(region_id);
        let allow_sensitive = self
            .coordinator
            .peer_config(region_id)
            .is_none_or(|peer| peer.allow_sensitive_failover);
        let epoch = self
            .capacities
            .get(&region_id)
            .map_or(0, |existing| existing.epoch);
        let snapshot = summarize_region_capacity(region_name, state, epoch, workers, now_unix_ms)
            .with_allow_sensitive(allow_sensitive);
        self.capacities.insert(region_id, snapshot.clone());
        Some(snapshot)
    }

    /// Look up the latest [`RegionCapacitySnapshot`] for `region_name`.
    pub fn region_capacity(&self, region_name: &str) -> Option<&RegionCapacitySnapshot> {
        let region_id = self.coordinator.region_id_by_name(region_name)?;
        self.capacities.get(&region_id)
    }

    /// Operator-cordon `region_name` so new placements skip it with
    /// [`RegionSkipReason::RegionCordoned`].
    ///
    /// Returns `true` if `region_name` is configured in the coordinator, `false` if unknown.
    pub fn cordon_region(&mut self, region_name: &str) -> bool {
        let Some(region_id) = self.coordinator.region_id_by_name(region_name) else {
            return false;
        };
        self.cordoned_regions.insert(region_id);
        true
    }

    /// Remove an operator cordon from `region_name`.
    ///
    /// Returns `true` if the region was previously cordoned.
    pub fn uncordon_region(&mut self, region_name: &str) -> bool {
        let Some(region_id) = self.coordinator.region_id_by_name(region_name) else {
            return false;
        };
        self.cordoned_regions.remove(&region_id)
    }

    /// Returns `true` if `region_name` is currently operator-cordoned.
    pub fn is_region_cordoned(&self, region_name: &str) -> bool {
        self.coordinator
            .region_id_by_name(region_name)
            .is_some_and(|region_id| self.cordoned_regions.contains(&region_id))
    }

    /// Evaluate `pref` and `req` deterministically and select the highest-priority eligible
    /// region, recording an audit trail of every skipped region.
    pub fn select_region(
        &mut self,
        pref: &RegionPreference,
        req: &RegionPlacementDemand,
    ) -> FallbackDecision {
        if pref.ordered_regions.is_empty() {
            self.stats.exhausted_placements = self.stats.exhausted_placements.saturating_add(1);
            return FallbackDecision::Exhausted {
                skipped: Vec::new(),
            };
        }

        let candidates = self.build_candidate_list(pref);
        let mut skipped = Vec::new();

        for (idx, region_name) in candidates.into_iter().enumerate() {
            if !pref.allow_fallback && idx > 0 {
                break;
            }

            let Some(region_id) = self.coordinator.region_id_by_name(&region_name) else {
                self.stats.record_skip(RegionSkipReason::UnknownRegion);
                skipped.push(FallbackAttempt {
                    region_name,
                    region_id: None,
                    reason: RegionSkipReason::UnknownRegion,
                });
                continue;
            };

            let health_skip = match self.coordinator.region_state(region_id) {
                RegionState::Healthy => None,
                RegionState::Degraded => Some(RegionSkipReason::RegionDegraded),
                RegionState::Blackout => Some(RegionSkipReason::RegionBlackout),
                RegionState::Recovering => Some(RegionSkipReason::RegionRecovering),
            };
            if let Some(reason) = health_skip {
                self.stats.record_skip(reason);
                skipped.push(FallbackAttempt {
                    region_name,
                    region_id: Some(region_id),
                    reason,
                });
                continue;
            }

            if self.cordoned_regions.contains(&region_id) {
                self.stats.record_skip(RegionSkipReason::RegionCordoned);
                skipped.push(FallbackAttempt {
                    region_name,
                    region_id: Some(region_id),
                    reason: RegionSkipReason::RegionCordoned,
                });
                continue;
            }

            if req.sensitive
                && !self
                    .coordinator
                    .peer_config(region_id)
                    .is_some_and(|peer| peer.allow_sensitive_failover)
            {
                self.stats
                    .record_skip(RegionSkipReason::SensitiveNotPermitted);
                skipped.push(FallbackAttempt {
                    region_name,
                    region_id: Some(region_id),
                    reason: RegionSkipReason::SensitiveNotPermitted,
                });
                continue;
            }

            let Some(snapshot) = self.capacities.get(&region_id) else {
                self.stats
                    .record_skip(RegionSkipReason::InsufficientCapacity);
                skipped.push(FallbackAttempt {
                    region_name,
                    region_id: Some(region_id),
                    reason: RegionSkipReason::InsufficientCapacity,
                });
                continue;
            };

            let mut effective_snapshot = snapshot.clone();
            effective_snapshot.state = self.coordinator.region_state(region_id);
            if let Err(reason) = effective_snapshot.can_admit(
                req.cpu_millis,
                req.memory_mib,
                req.gpu_count,
                req.gpu_kind,
                req.tier,
                req.sensitive,
            ) {
                self.stats.record_skip(reason);
                skipped.push(FallbackAttempt {
                    region_name,
                    region_id: Some(region_id),
                    reason,
                });
                continue;
            }

            let is_primary = idx == 0;
            if is_primary {
                self.stats.primary_placements = self.stats.primary_placements.saturating_add(1);
            } else {
                self.stats.fallback_placements = self.stats.fallback_placements.saturating_add(1);
            }

            return FallbackDecision::Selected {
                region_name,
                region_id,
                is_primary,
                fallback_index: idx,
                skipped,
            };
        }

        self.stats.exhausted_placements = self.stats.exhausted_placements.saturating_add(1);
        FallbackDecision::Exhausted { skipped }
    }

    fn build_candidate_list(&self, pref: &RegionPreference) -> Vec<String> {
        let mut candidates = Vec::with_capacity(pref.ordered_regions.len());
        let mut seen = HashSet::with_capacity(pref.ordered_regions.len());

        for name in &pref.ordered_regions {
            if seen.insert(name.clone()) {
                candidates.push(name.clone());
            }
        }

        if pref.allow_fallback
            && pref.expand_replication_group
            && let Some(primary_name) = candidates.first()
            && let Some(primary_id) = self.coordinator.region_id_by_name(primary_name)
        {
            for peer in self.coordinator.replication_group_peers(primary_id) {
                if seen.insert(peer.region_name.clone()) {
                    candidates.push(peer.region_name.clone());
                }
            }
        }

        candidates
    }

    /// Resolve the numeric `region_id` (matching [`rvisor_protocol::JobId::region_id`])
    /// from a [`FallbackDecision`] if a configured region was selected.
    pub fn resolve_job_region_id(&self, decision: &FallbackDecision) -> Option<u16> {
        match decision {
            FallbackDecision::Selected { region_id, .. } => {
                pack_region_shard_id(*region_id, 0)?;
                self.coordinator.region_name(*region_id).map(|_| *region_id)
            }
            FallbackDecision::Exhausted { .. } => None,
        }
    }

    /// Return a snapshot of cumulative fallback placement counters.
    pub const fn stats(&self) -> RegionFallbackStats {
        self.stats
    }
}
