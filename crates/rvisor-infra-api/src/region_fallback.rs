//! Multi-region fallback router for `rvisor-infra-api` (`#2902`).
//!
//! Evaluates ordered `regions` / `fallback_regions` preferences against live
//! `rvisor-infra-membership` blackout state, operator cordons, and regional
//! capacity snapshots. Designed for near-zero overhead on the single-region
//! fast path (zero locks / zero allocations when no fallback regions are
//! requested; read-locked lookup with atomic counters when multi-region
//! routing is active).

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_membership::{
    MembershipEvent, RegionCapacitySnapshot, RegionSkipReason, RegionState, RegionStatusEvent,
    RegionStatusRecord, WorkerRecord, summarize_region_capacity,
};
use rvisor_protocol::{GpuKind, JobTier};

/// Maximum number of ordered regions accepted on a create request.
pub const MAX_FALLBACK_REGIONS: usize = 32;

/// Static configuration of one known region registered with [`RegionFallbackRouter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionEndpointEntry {
    /// Numeric region identifier packed into `JobId` / `AffinityHint::region_id`.
    pub region_id: u16,
    /// Canonical region name (e.g. `"us-east-1"`).
    pub region_name: String,
    /// Whether `sensitive` workloads may fail over into this region.
    pub allow_sensitive_failover: bool,
}

/// Workload resource demand evaluated against regional capacity snapshots.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RegionFallbackDemand {
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub gpu_count: u16,
    pub gpu_kind: GpuKind,
    pub tier: JobTier,
    pub sensitive: bool,
}

impl Default for RegionFallbackDemand {
    fn default() -> Self {
        Self {
            cpu_millis: 1000,
            memory_mib: 512,
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            sensitive: false,
        }
    }
}

/// Record of a single candidate region skipped during fallback selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedRegion {
    pub region_name: String,
    pub region_id: Option<u16>,
    pub reason: RegionSkipReason,
}

/// Result of evaluating an ordered region preference against live region health and capacity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegionFallbackDecision {
    Selected {
        region_name: String,
        region_id: u16,
        is_primary: bool,
        fallback_index: usize,
        skipped: Vec<SkippedRegion>,
    },
    Exhausted {
        skipped: Vec<SkippedRegion>,
    },
}

impl RegionFallbackDecision {
    #[inline]
    pub fn selected_region_name(&self) -> Option<&str> {
        match self {
            Self::Selected { region_name, .. } => Some(region_name.as_str()),
            Self::Exhausted { .. } => None,
        }
    }

    #[inline]
    pub const fn selected_region_id(&self) -> Option<u16> {
        match self {
            Self::Selected { region_id, .. } => Some(*region_id),
            Self::Exhausted { .. } => None,
        }
    }
}

/// Atomic counters snapshot for [`RegionFallbackRouter`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RegionFallbackRouterStats {
    pub primary_placements: u64,
    pub fallback_placements: u64,
    pub exhausted_placements: u64,
}

struct RegionEntryState {
    config: RegionEndpointEntry,
    state: RegionState,
    epoch: u64,
    cordoned: bool,
    capacity: Option<RegionCapacitySnapshot>,
}

struct RouterInner {
    by_name: HashMap<String, usize>,
    regions: Vec<RegionEntryState>,
}

/// Concurrent, read-optimized multi-region fallback router for `rvisor-infra-api`.
pub struct RegionFallbackRouter {
    inner: RwLock<RouterInner>,
    primary_placements: AtomicU64,
    fallback_placements: AtomicU64,
    exhausted_placements: AtomicU64,
}

impl RegionFallbackRouter {
    /// Create a new router from a list of known region endpoints.
    pub fn new(entries: Vec<RegionEndpointEntry>) -> Result<Self, String> {
        let mut by_name = HashMap::with_capacity(entries.len());
        let mut seen_ids = HashSet::with_capacity(entries.len());
        let mut regions = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.region_name.is_empty() {
                return Err(format!(
                    "region_id {} has an empty region_name",
                    entry.region_id
                ));
            }
            if !seen_ids.insert(entry.region_id) {
                return Err(format!("duplicate region_id {}", entry.region_id));
            }
            if by_name.contains_key(&entry.region_name) {
                return Err(format!("duplicate region_name `{}`", entry.region_name));
            }
            let idx = regions.len();
            by_name.insert(entry.region_name.clone(), idx);
            regions.push(RegionEntryState {
                config: entry,
                state: RegionState::Healthy,
                epoch: 0,
                cordoned: false,
                capacity: None,
            });
        }
        Ok(Self {
            inner: RwLock::new(RouterInner { by_name, regions }),
            primary_placements: AtomicU64::new(0),
            fallback_placements: AtomicU64::new(0),
            exhausted_placements: AtomicU64::new(0),
        })
    }

    /// Apply a live [`MembershipEvent`] (`RegionStatusChanged` updates health state).
    pub fn apply_membership_event(&self, event: &MembershipEvent) -> bool {
        match event {
            MembershipEvent::RegionStatusChanged(ev) => self.apply_region_event(ev),
            _ => false,
        }
    }

    /// Apply a [`RegionStatusEvent`] from membership.
    pub fn apply_region_event(&self, event: &RegionStatusEvent) -> bool {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(&idx) = inner.by_name.get(&event.region_id) else {
            return false;
        };
        let entry = &mut inner.regions[idx];
        if event.epoch < entry.epoch {
            return false;
        }
        entry.state = event.state;
        entry.epoch = event.epoch;
        if let Some(cap) = entry.capacity.as_mut() {
            cap.state = event.state;
            cap.epoch = event.epoch;
        }
        true
    }

    /// Apply a replicated [`RegionStatusRecord`] snapshot from membership.
    pub fn apply_region_status(&self, record: &RegionStatusRecord) -> bool {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(&idx) = inner.by_name.get(&record.region_id) else {
            return false;
        };
        let entry = &mut inner.regions[idx];
        if record.epoch < entry.epoch {
            return false;
        }
        entry.state = record.state;
        entry.epoch = record.epoch;
        if let Some(cap) = entry.capacity.as_mut() {
            cap.state = record.state;
            cap.epoch = record.epoch;
        }
        true
    }

    /// Install or refresh a [`RegionCapacitySnapshot`] for a known region.
    pub fn update_region_capacity(&self, mut snapshot: RegionCapacitySnapshot) -> bool {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(&idx) = inner.by_name.get(&snapshot.region_id) else {
            return false;
        };
        let entry = &mut inner.regions[idx];
        if snapshot.epoch < entry.epoch {
            snapshot.state = entry.state;
            snapshot.epoch = entry.epoch;
        } else {
            entry.state = snapshot.state;
            entry.epoch = snapshot.epoch;
        }
        entry.capacity = Some(snapshot);
        true
    }

    /// Summarize `workers` into a [`RegionCapacitySnapshot`] and store it for `region_name`.
    pub fn update_region_capacity_from_workers(
        &self,
        region_name: &str,
        workers: &[WorkerRecord],
        now_unix_ms: u64,
    ) -> Option<RegionCapacitySnapshot> {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let &idx = inner.by_name.get(region_name)?;
        let entry = &mut inner.regions[idx];
        let snap =
            summarize_region_capacity(region_name, entry.state, entry.epoch, workers, now_unix_ms);
        entry.capacity = Some(snap.clone());
        Some(snap)
    }

    /// Operator-cordon a region so new placements skip it.
    pub fn cordon_region(&self, region_name: &str) -> bool {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(&idx) = inner.by_name.get(region_name) else {
            return false;
        };
        inner.regions[idx].cordoned = true;
        true
    }

    /// Clear an operator cordon on a region.
    pub fn uncordon_region(&self, region_name: &str) -> bool {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(&idx) = inner.by_name.get(region_name) else {
            return false;
        };
        inner.regions[idx].cordoned = false;
        true
    }

    /// Select the first healthy, uncordoned, sufficiently provisioned region from `ordered_regions`.
    ///
    /// When `allow_fallback` is `false`, only `ordered_regions[0]` is evaluated.
    pub fn select_region(
        &self,
        ordered_regions: &[String],
        allow_fallback: bool,
        demand: &RegionFallbackDemand,
    ) -> RegionFallbackDecision {
        if ordered_regions.is_empty() {
            self.exhausted_placements.fetch_add(1, Ordering::Relaxed);
            return RegionFallbackDecision::Exhausted {
                skipped: Vec::new(),
            };
        }

        let candidates = if allow_fallback {
            ordered_regions
        } else {
            &ordered_regions[..1]
        };

        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut skipped = Vec::new();

        for (idx, region_name) in candidates.iter().enumerate() {
            let Some(&entry_idx) = inner.by_name.get(region_name.as_str()) else {
                skipped.push(SkippedRegion {
                    region_name: region_name.clone(),
                    region_id: None,
                    reason: RegionSkipReason::UnknownRegion,
                });
                continue;
            };
            let entry = &inner.regions[entry_idx];
            let region_id = entry.config.region_id;

            if entry.cordoned {
                skipped.push(SkippedRegion {
                    region_name: region_name.clone(),
                    region_id: Some(region_id),
                    reason: RegionSkipReason::RegionCordoned,
                });
                continue;
            }

            let state_reason = match entry.state {
                RegionState::Healthy => None,
                RegionState::Degraded => Some(RegionSkipReason::RegionDegraded),
                RegionState::Blackout => Some(RegionSkipReason::RegionBlackout),
                RegionState::Recovering => Some(RegionSkipReason::RegionRecovering),
            };
            if let Some(reason) = state_reason {
                skipped.push(SkippedRegion {
                    region_name: region_name.clone(),
                    region_id: Some(region_id),
                    reason,
                });
                continue;
            }

            if demand.sensitive && idx > 0 && !entry.config.allow_sensitive_failover {
                skipped.push(SkippedRegion {
                    region_name: region_name.clone(),
                    region_id: Some(region_id),
                    reason: RegionSkipReason::SensitiveNotPermitted,
                });
                continue;
            }

            if let Some(ref cap) = entry.capacity
                && let Err(reason) = cap.can_admit(
                    demand.cpu_millis,
                    demand.memory_mib,
                    demand.gpu_count,
                    demand.gpu_kind,
                    demand.tier,
                    demand.sensitive,
                )
            {
                skipped.push(SkippedRegion {
                    region_name: region_name.clone(),
                    region_id: Some(region_id),
                    reason,
                });
                continue;
            }

            let is_primary = idx == 0;
            if is_primary {
                self.primary_placements.fetch_add(1, Ordering::Relaxed);
            } else {
                self.fallback_placements.fetch_add(1, Ordering::Relaxed);
            }
            return RegionFallbackDecision::Selected {
                region_name: region_name.clone(),
                region_id,
                is_primary,
                fallback_index: idx,
                skipped,
            };
        }

        self.exhausted_placements.fetch_add(1, Ordering::Relaxed);
        RegionFallbackDecision::Exhausted { skipped }
    }

    /// Snapshot atomic placement statistics.
    pub fn stats(&self) -> RegionFallbackRouterStats {
        RegionFallbackRouterStats {
            primary_placements: self.primary_placements.load(Ordering::Relaxed),
            fallback_placements: self.fallback_placements.load(Ordering::Relaxed),
            exhausted_placements: self.exhausted_placements.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
#[path = "region_fallback_test.rs"]
mod tests;
