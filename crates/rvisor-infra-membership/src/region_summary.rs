//! Regional capacity summaries, admission checks, and ordered region status directory.
//!
//! Aggregates live membership [`WorkerRecord`]s and replicated [`RegionStatusRecord`]s
//! into per-region [`RegionCapacitySnapshot`]s consumed by multi-region placement and
//! failover planners.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use rvisor_protocol::{GpuKind, JobTier};

use crate::types::{
    MembershipEvent, RegionState, RegionStatusEvent, RegionStatusRecord, WorkerRecord,
};

/// Reason a candidate region was skipped during multi-region placement evaluation.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum RegionSkipReason {
    /// Region name is not registered in the topology or directory.
    UnknownRegion,
    /// Region is currently in [`RegionState::Degraded`].
    RegionDegraded,
    /// Region is currently in [`RegionState::Blackout`].
    RegionBlackout,
    /// Region is currently in [`RegionState::Recovering`].
    RegionRecovering,
    /// Region has been explicitly cordoned by an operator.
    RegionCordoned,
    /// Region lacks sufficient free CPU/RAM or eligible healthy workers for the requested tier.
    InsufficientCapacity,
    /// Region lacks available workers with the requested GPU class and count.
    NoMatchingGpuClass,
    /// Workload requires `sensitive` isolation, which this region does not permit.
    SensitiveNotPermitted,
}

impl RegionSkipReason {
    /// Canonical lowercase identifier for metrics, logs, and audit trails.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownRegion => "unknown_region",
            Self::RegionDegraded => "region_degraded",
            Self::RegionBlackout => "region_blackout",
            Self::RegionRecovering => "region_recovering",
            Self::RegionCordoned => "region_cordoned",
            Self::InsufficientCapacity => "insufficient_capacity",
            Self::NoMatchingGpuClass => "no_matching_gpu_class",
            Self::SensitiveNotPermitted => "sensitive_not_permitted",
        }
    }
}

impl fmt::Display for RegionSkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Aggregated GPU capacity for one advertised GPU model / class within a region.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionGpuCapacity {
    /// Advertised GPU model string (e.g. `"NVIDIA H100 80GB HBM3"`).
    pub gpu_kind: String,
    /// Number of currently free assignable GPU slots of this class.
    pub free_gpus: u32,
    /// Total assignable GPU slots of this class across healthy workers.
    pub total_gpus: u32,
    /// Number of distinct healthy workers offering at least one slot of this class.
    pub available_workers: u32,
}

/// Point-in-time health and resource capacity summary for a single region.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionCapacitySnapshot {
    pub region_id: String,
    pub state: RegionState,
    pub epoch: u64,
    pub healthy_workers: u32,
    pub total_workers: u32,
    pub free_cpu_millis: u64,
    pub free_memory_mib: u64,
    pub on_demand_workers: u32,
    pub spot_workers: u32,
    pub gpus: Vec<RegionGpuCapacity>,
    pub allow_sensitive: bool,
    pub updated_at_unix_ms: u64,
}

impl RegionCapacitySnapshot {
    /// Return a copy of this snapshot with `allow_sensitive` updated.
    pub fn with_allow_sensitive(mut self, allow_sensitive: bool) -> Self {
        self.allow_sensitive = allow_sensitive;
        self
    }

    /// Check whether this region can admit a placement with the given resource, GPU,
    /// tier, and sensitivity requirements.
    pub fn can_admit(
        &self,
        cpu_millis: u32,
        memory_mib: u32,
        gpu_count: u16,
        gpu_kind: GpuKind,
        tier: JobTier,
        sensitive: bool,
    ) -> Result<(), RegionSkipReason> {
        match self.state {
            RegionState::Healthy => {}
            RegionState::Degraded => return Err(RegionSkipReason::RegionDegraded),
            RegionState::Blackout => return Err(RegionSkipReason::RegionBlackout),
            RegionState::Recovering => return Err(RegionSkipReason::RegionRecovering),
        }

        if sensitive && !self.allow_sensitive {
            return Err(RegionSkipReason::SensitiveNotPermitted);
        }

        if self.healthy_workers == 0 {
            return Err(RegionSkipReason::InsufficientCapacity);
        }

        let has_eligible_tier_worker = match tier {
            JobTier::OnDemand => self.on_demand_workers > 0,
            JobTier::Spot | JobTier::Batch => self.on_demand_workers > 0 || self.spot_workers > 0,
        };
        if !has_eligible_tier_worker {
            return Err(RegionSkipReason::InsufficientCapacity);
        }

        if self.free_cpu_millis < u64::from(cpu_millis)
            || self.free_memory_mib < u64::from(memory_mib)
        {
            return Err(RegionSkipReason::InsufficientCapacity);
        }

        if gpu_count > 0 {
            let needed = u32::from(gpu_count);
            let has_matching_gpu = self.gpus.iter().any(|gpu| {
                gpu.available_workers > 0
                    && gpu.free_gpus >= needed
                    && gpu_kind.matches(&gpu.gpu_kind)
            });
            if !has_matching_gpu {
                return Err(RegionSkipReason::NoMatchingGpuClass);
            }
        }

        Ok(())
    }
}

/// Aggregate live, non-draining membership [`WorkerRecord`]s in `region_id` into a
/// [`RegionCapacitySnapshot`].
///
/// Only [`crate::WorkerStatus::Active`] workers contribute to `healthy_workers`,
/// `free_cpu_millis`, `free_memory_mib`, `on_demand_workers`, `spot_workers`, and `gpus`.
/// Non-departed workers (`Active`, `Draining`, `Cordoned`) are counted in `total_workers`.
/// `allow_sensitive` defaults to `true`; callers may override it via
/// [`RegionCapacitySnapshot::with_allow_sensitive`].
pub fn summarize_region_capacity(
    region_id: &str,
    state: RegionState,
    epoch: u64,
    workers: &[WorkerRecord],
    now_unix_ms: u64,
) -> RegionCapacitySnapshot {
    let mut healthy_workers: u32 = 0;
    let mut total_workers: u32 = 0;
    let mut free_cpu_millis: u64 = 0;
    let mut free_memory_mib: u64 = 0;
    let mut on_demand_workers: u32 = 0;
    let mut spot_workers: u32 = 0;
    let mut gpu_map: BTreeMap<String, RegionGpuCapacity> = BTreeMap::new();

    for worker in workers {
        if worker.locality.region_id != region_id || worker.status.is_departed() {
            continue;
        }
        total_workers = total_workers.saturating_add(1);

        if !worker.status.is_active() {
            continue;
        }

        healthy_workers = healthy_workers.saturating_add(1);
        free_cpu_millis = free_cpu_millis.saturating_add(u64::from(worker.probe.total_cpu_millis));
        free_memory_mib = free_memory_mib.saturating_add(u64::from(worker.probe.total_memory_mib));

        if worker.probe.reclaimable {
            spot_workers = spot_workers.saturating_add(1);
        } else {
            on_demand_workers = on_demand_workers.saturating_add(1);
        }

        if !worker.probe.gpu_classes.is_empty() {
            let mut seen_models: BTreeSet<&str> = BTreeSet::new();
            for slot in &worker.probe.gpu_classes {
                if slot.count == 0 {
                    continue;
                }
                let model = if slot.model.is_empty() {
                    "gpu"
                } else {
                    slot.model.as_str()
                };
                let entry = gpu_map
                    .entry(model.to_owned())
                    .or_insert_with(|| RegionGpuCapacity {
                        gpu_kind: model.to_owned(),
                        free_gpus: 0,
                        total_gpus: 0,
                        available_workers: 0,
                    });
                entry.free_gpus = entry.free_gpus.saturating_add(u32::from(slot.count));
                entry.total_gpus = entry.total_gpus.saturating_add(u32::from(slot.count));
                if seen_models.insert(model) {
                    entry.available_workers = entry.available_workers.saturating_add(1);
                }
            }
        } else if worker.probe.gpu_count > 0 {
            let entry = gpu_map
                .entry("gpu".to_owned())
                .or_insert_with(|| RegionGpuCapacity {
                    gpu_kind: "gpu".to_owned(),
                    free_gpus: 0,
                    total_gpus: 0,
                    available_workers: 0,
                });
            entry.free_gpus = entry
                .free_gpus
                .saturating_add(u32::from(worker.probe.gpu_count));
            entry.total_gpus = entry
                .total_gpus
                .saturating_add(u32::from(worker.probe.gpu_count));
            entry.available_workers = entry.available_workers.saturating_add(1);
        }
    }

    RegionCapacitySnapshot {
        region_id: region_id.to_owned(),
        state,
        epoch,
        healthy_workers,
        total_workers,
        free_cpu_millis,
        free_memory_mib,
        on_demand_workers,
        spot_workers,
        gpus: gpu_map.into_values().collect(),
        allow_sensitive: true,
        updated_at_unix_ms: now_unix_ms,
    }
}

/// Directory combining replicated [`RegionStatusRecord`]s with live
/// [`RegionCapacitySnapshot`]s for ordered multi-region health and capacity queries.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RegionStatusDirectory {
    statuses: BTreeMap<String, RegionStatusRecord>,
    capacities: BTreeMap<String, RegionCapacitySnapshot>,
}

impl RegionStatusDirectory {
    /// Create an empty [`RegionStatusDirectory`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or update a region's [`RegionStatusRecord`] using monotonic epoch fencing.
    ///
    /// Returns `false` if an existing record for the same region already has a non-zero epoch
    /// greater than or equal to `record.epoch` (including rejecting an `epoch == 0` overwrite
    /// of a higher-epoch record).
    pub fn upsert_status(&mut self, record: RegionStatusRecord) -> bool {
        if let Some(existing) = self.statuses.get(&record.region_id)
            && existing.epoch > 0
            && record.epoch <= existing.epoch
        {
            return false;
        }
        if let Some(cap) = self.capacities.get_mut(&record.region_id) {
            cap.state = record.state;
            cap.epoch = record.epoch;
            cap.updated_at_unix_ms = record.updated_at_unix_ms;
        }
        self.statuses.insert(record.region_id.clone(), record);
        true
    }

    /// Apply a replicated [`RegionStatusEvent`] using monotonic epoch fencing.
    pub fn apply_event(&mut self, event: &RegionStatusEvent) -> bool {
        self.upsert_status(RegionStatusRecord {
            region_id: event.region_id.clone(),
            state: event.state,
            epoch: event.epoch,
            updated_at_unix_ms: event.updated_at_unix_ms,
            reason: event.reason.clone(),
        })
    }

    /// Apply a [`MembershipEvent`], updating region status on
    /// [`MembershipEvent::RegionStatusChanged`] and ignoring unrelated events.
    pub fn apply_membership_event(&mut self, event: &MembershipEvent) -> bool {
        match event {
            MembershipEvent::RegionStatusChanged(region_event) => self.apply_event(region_event),
            _ => false,
        }
    }

    /// Insert or replace the [`RegionCapacitySnapshot`] for `snapshot.region_id`.
    ///
    /// If a status record already exists for the region, the snapshot's `state` and `epoch`
    /// are synchronized with the authoritative status record.
    pub fn upsert_capacity(&mut self, mut snapshot: RegionCapacitySnapshot) {
        if let Some(status) = self.statuses.get(&snapshot.region_id) {
            snapshot.state = status.state;
            snapshot.epoch = status.epoch;
        }
        self.capacities.insert(snapshot.region_id.clone(), snapshot);
    }

    /// Recompute [`RegionCapacitySnapshot`]s for all tracked regions (and any regions
    /// present in `workers`) from membership [`WorkerRecord`]s, preserving each region's
    /// existing `allow_sensitive` setting if already present.
    pub fn refresh_from_workers(&mut self, workers: &[WorkerRecord], now_unix_ms: u64) {
        let mut region_ids: BTreeSet<String> = self.statuses.keys().cloned().collect();
        for worker in workers {
            if !worker.locality.region_id.is_empty() && !worker.status.is_departed() {
                region_ids.insert(worker.locality.region_id.clone());
            }
        }

        for region_id in region_ids {
            let (state, epoch) = self
                .statuses
                .get(&region_id)
                .map_or((RegionState::Healthy, 0), |rec| (rec.state, rec.epoch));
            let allow_sensitive = self
                .capacities
                .get(&region_id)
                .is_none_or(|cap| cap.allow_sensitive);
            let snapshot =
                summarize_region_capacity(&region_id, state, epoch, workers, now_unix_ms)
                    .with_allow_sensitive(allow_sensitive);
            self.capacities.insert(region_id, snapshot);
        }
    }

    /// Look up the latest [`RegionStatusRecord`] for `region_id`.
    pub fn status(&self, region_id: &str) -> Option<&RegionStatusRecord> {
        self.statuses.get(region_id)
    }

    /// Look up the latest [`RegionCapacitySnapshot`] for `region_id`.
    pub fn capacity(&self, region_id: &str) -> Option<&RegionCapacitySnapshot> {
        self.capacities.get(region_id)
    }

    /// Return all tracked [`RegionStatusRecord`]s in deterministic `region_id` order.
    pub fn list_statuses(&self) -> Vec<&RegionStatusRecord> {
        self.statuses.values().collect()
    }

    /// Return all tracked [`RegionCapacitySnapshot`]s in deterministic `region_id` order.
    pub fn list_capacities(&self) -> Vec<&RegionCapacitySnapshot> {
        self.capacities.values().collect()
    }

    /// Query capacity snapshots in the caller's exact preference order, returning
    /// `None` for regions that have no recorded snapshot.
    pub fn ordered_snapshots<'a>(
        &'a self,
        preferred_regions: &'a [String],
    ) -> Vec<(&'a str, Option<&'a RegionCapacitySnapshot>)> {
        preferred_regions
            .iter()
            .map(|region_id| (region_id.as_str(), self.capacities.get(region_id)))
            .collect()
    }

    /// Return snapshots for the subset of `preferred_regions` that are currently
    /// [`RegionState::Healthy`], preserving preference order.
    pub fn ordered_healthy_snapshots(
        &self,
        preferred_regions: &[String],
    ) -> Vec<&RegionCapacitySnapshot> {
        preferred_regions
            .iter()
            .filter_map(|region_id| {
                let snapshot = self.capacities.get(region_id)?;
                (snapshot.state == RegionState::Healthy).then_some(snapshot)
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "region_summary_test.rs"]
mod tests;
