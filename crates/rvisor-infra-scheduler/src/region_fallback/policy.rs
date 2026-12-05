//! Policy, demand, decision, and telemetry types for ordered multi-region placement fallback.

use std::collections::HashSet;
use std::fmt;

pub use rvisor_infra_membership::RegionSkipReason;
use rvisor_protocol::{GpuKind, JobRuntime, JobTier, MIN_RAM_MIB, MIN_VCPU_MILLIS};

/// Maximum number of explicit regions permitted in a [`RegionPreference`].
pub const MAX_ORDERED_REGIONS: usize = 32;

/// Validation error returned when constructing or validating a [`RegionPreference`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegionPreferenceError {
    /// `ordered_regions` must contain at least one primary region.
    EmptyRegions,
    /// `ordered_regions` exceeded [`MAX_ORDERED_REGIONS`].
    TooManyRegions { count: usize, max: usize },
    /// An entry in `ordered_regions` was empty.
    EmptyRegionName { index: usize },
    /// A region name appeared more than once in `ordered_regions`.
    DuplicateRegion(String),
}

impl fmt::Display for RegionPreferenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRegions => f.write_str("ordered_regions must not be empty"),
            Self::TooManyRegions { count, max } => {
                write!(
                    f,
                    "ordered_regions has {count} entries, exceeding maximum {max}"
                )
            }
            Self::EmptyRegionName { index } => {
                write!(f, "ordered_regions[{index}] must not be empty")
            }
            Self::DuplicateRegion(name) => {
                write!(f, "duplicate region '{name}' in ordered_regions")
            }
        }
    }
}

impl std::error::Error for RegionPreferenceError {}

/// Ordered multi-region placement preference and failover policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionPreference {
    /// Regions evaluated in strict preference order (`ordered_regions[0]` is primary).
    pub ordered_regions: Vec<String>,
    /// When `false`, strictly pins placement to `ordered_regions[0]`.
    /// When `true`, walks `ordered_regions` in order (and optionally expands to peers in
    /// the primary region's [`crate::ReplicationGroup`] when `expand_replication_group` is set).
    pub allow_fallback: bool,
    /// When `true` (and `allow_fallback` is `true`), appends remaining peers from the primary
    /// region's [`crate::ReplicationGroup`] sorted deterministically by ascending `region_id`.
    pub expand_replication_group: bool,
}

impl RegionPreference {
    /// Construct and validate a [`RegionPreference`].
    pub fn new(
        ordered_regions: Vec<String>,
        allow_fallback: bool,
        expand_replication_group: bool,
    ) -> Result<Self, RegionPreferenceError> {
        let pref = Self {
            ordered_regions,
            allow_fallback,
            expand_replication_group,
        };
        pref.validate()?;
        Ok(pref)
    }

    /// Pin placement strictly to `primary` with failover disabled.
    pub fn pinned(primary: impl Into<String>) -> Result<Self, RegionPreferenceError> {
        Self::new(vec![primary.into()], false, false)
    }

    /// Walk an explicit preference list in order without expanding into other replication-group
    /// peers (`allow_fallback = true`, `expand_replication_group = false`).
    pub fn with_fallback(ordered_regions: Vec<String>) -> Result<Self, RegionPreferenceError> {
        Self::new(ordered_regions, true, false)
    }

    /// Prefer `primary` and automatically fall back to healthy peers in `primary`'s
    /// [`crate::ReplicationGroup`] (`allow_fallback = true`, `expand_replication_group = true`).
    pub fn with_replication_group_fallback(
        primary: impl Into<String>,
    ) -> Result<Self, RegionPreferenceError> {
        Self::new(vec![primary.into()], true, true)
    }

    /// Validate that `ordered_regions` is non-empty, within [`MAX_ORDERED_REGIONS`],
    /// and contains no empty or duplicate region names.
    pub fn validate(&self) -> Result<(), RegionPreferenceError> {
        if self.ordered_regions.is_empty() {
            return Err(RegionPreferenceError::EmptyRegions);
        }
        if self.ordered_regions.len() > MAX_ORDERED_REGIONS {
            return Err(RegionPreferenceError::TooManyRegions {
                count: self.ordered_regions.len(),
                max: MAX_ORDERED_REGIONS,
            });
        }
        let mut seen = HashSet::with_capacity(self.ordered_regions.len());
        for (index, region) in self.ordered_regions.iter().enumerate() {
            if region.is_empty() {
                return Err(RegionPreferenceError::EmptyRegionName { index });
            }
            if !seen.insert(region.as_str()) {
                return Err(RegionPreferenceError::DuplicateRegion(region.clone()));
            }
        }
        Ok(())
    }

    /// Return the primary (index 0) region name, if present.
    pub fn primary(&self) -> Option<&str> {
        self.ordered_regions.first().map(String::as_str)
    }
}

/// Resource, GPU, tier, runtime, and sensitivity demand evaluated against candidate regions.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct RegionPlacementDemand {
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub gpu_count: u16,
    pub gpu_kind: GpuKind,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub sensitive: bool,
}

impl Default for RegionPlacementDemand {
    fn default() -> Self {
        Self {
            cpu_millis: MIN_VCPU_MILLIS,
            memory_mib: MIN_RAM_MIB,
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Warden,
            sensitive: false,
        }
    }
}

impl RegionPlacementDemand {
    /// Construct a CPU-only placement demand.
    pub const fn cpu_only(cpu_millis: u32, memory_mib: u32, tier: JobTier) -> Self {
        Self {
            cpu_millis,
            memory_mib,
            gpu_count: 0,
            gpu_kind: GpuKind::ANY,
            tier,
            runtime: JobRuntime::Warden,
            sensitive: false,
        }
    }

    /// Attach a GPU requirement to this demand.
    pub const fn with_gpu(mut self, gpu_count: u16, gpu_kind: GpuKind) -> Self {
        self.gpu_count = gpu_count;
        self.gpu_kind = gpu_kind;
        self
    }

    /// Mark whether this demand requires a `sensitive`-capable region.
    pub const fn with_sensitive(mut self, sensitive: bool) -> Self {
        self.sensitive = sensitive;
        self
    }

    /// Set the target [`JobRuntime`] for this demand.
    pub const fn with_runtime(mut self, runtime: JobRuntime) -> Self {
        self.runtime = runtime;
        self
    }
}

/// Audit record capturing why one higher-priority candidate region was skipped.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct FallbackAttempt {
    pub region_name: String,
    pub region_id: Option<u16>,
    pub reason: RegionSkipReason,
}

/// Deterministic outcome of evaluating a [`RegionPreference`] against live regional health
/// and capacity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FallbackDecision {
    /// A healthy, uncordoned region with sufficient capacity was selected.
    Selected {
        region_name: String,
        region_id: u16,
        is_primary: bool,
        fallback_index: usize,
        skipped: Vec<FallbackAttempt>,
    },
    /// No eligible candidate region could admit the placement.
    Exhausted { skipped: Vec<FallbackAttempt> },
}

impl FallbackDecision {
    /// Returns `true` if a region was selected.
    pub const fn is_selected(&self) -> bool {
        matches!(self, Self::Selected { .. })
    }

    /// Returns `true` if all candidate regions were exhausted.
    pub const fn is_exhausted(&self) -> bool {
        matches!(self, Self::Exhausted { .. })
    }

    /// Return the selected numeric `region_id`, if any.
    pub const fn selected_region_id(&self) -> Option<u16> {
        match self {
            Self::Selected { region_id, .. } => Some(*region_id),
            Self::Exhausted { .. } => None,
        }
    }

    /// Return the selected canonical `region_name`, if any.
    pub fn selected_region_name(&self) -> Option<&str> {
        match self {
            Self::Selected { region_name, .. } => Some(region_name.as_str()),
            Self::Exhausted { .. } => None,
        }
    }

    /// Return the ordered audit trail of skipped higher-priority regions.
    pub fn skipped(&self) -> &[FallbackAttempt] {
        match self {
            Self::Selected { skipped, .. } | Self::Exhausted { skipped } => skipped,
        }
    }
}

/// Cumulative counters tracked by [`crate::region_fallback::MultiRegionFallbackPlanner`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RegionFallbackStats {
    pub primary_placements: u64,
    pub fallback_placements: u64,
    pub exhausted_placements: u64,
    pub skipped_unknown_region: u64,
    pub skipped_degraded: u64,
    pub skipped_blackout: u64,
    pub skipped_recovering: u64,
    pub skipped_cordoned: u64,
    pub skipped_insufficient_capacity: u64,
    pub skipped_no_matching_gpu_class: u64,
    pub skipped_sensitive_not_permitted: u64,
}

impl RegionFallbackStats {
    /// Increment the counter corresponding to `reason`.
    pub fn record_skip(&mut self, reason: RegionSkipReason) {
        match reason {
            RegionSkipReason::UnknownRegion => {
                self.skipped_unknown_region = self.skipped_unknown_region.saturating_add(1);
            }
            RegionSkipReason::RegionDegraded => {
                self.skipped_degraded = self.skipped_degraded.saturating_add(1);
            }
            RegionSkipReason::RegionBlackout => {
                self.skipped_blackout = self.skipped_blackout.saturating_add(1);
            }
            RegionSkipReason::RegionRecovering => {
                self.skipped_recovering = self.skipped_recovering.saturating_add(1);
            }
            RegionSkipReason::RegionCordoned => {
                self.skipped_cordoned = self.skipped_cordoned.saturating_add(1);
            }
            RegionSkipReason::InsufficientCapacity => {
                self.skipped_insufficient_capacity =
                    self.skipped_insufficient_capacity.saturating_add(1);
            }
            RegionSkipReason::NoMatchingGpuClass => {
                self.skipped_no_matching_gpu_class =
                    self.skipped_no_matching_gpu_class.saturating_add(1);
            }
            RegionSkipReason::SensitiveNotPermitted => {
                self.skipped_sensitive_not_permitted =
                    self.skipped_sensitive_not_permitted.saturating_add(1);
            }
        }
    }

    /// Read the cumulative skip count for a specific [`RegionSkipReason`].
    pub const fn skip_count(&self, reason: RegionSkipReason) -> u64 {
        match reason {
            RegionSkipReason::UnknownRegion => self.skipped_unknown_region,
            RegionSkipReason::RegionDegraded => self.skipped_degraded,
            RegionSkipReason::RegionBlackout => self.skipped_blackout,
            RegionSkipReason::RegionRecovering => self.skipped_recovering,
            RegionSkipReason::RegionCordoned => self.skipped_cordoned,
            RegionSkipReason::InsufficientCapacity => self.skipped_insufficient_capacity,
            RegionSkipReason::NoMatchingGpuClass => self.skipped_no_matching_gpu_class,
            RegionSkipReason::SensitiveNotPermitted => self.skipped_sensitive_not_permitted,
        }
    }

    /// Total number of region skips recorded across all reasons.
    pub const fn total_skips(&self) -> u64 {
        self.skipped_unknown_region
            .saturating_add(self.skipped_degraded)
            .saturating_add(self.skipped_blackout)
            .saturating_add(self.skipped_recovering)
            .saturating_add(self.skipped_cordoned)
            .saturating_add(self.skipped_insufficient_capacity)
            .saturating_add(self.skipped_no_matching_gpu_class)
            .saturating_add(self.skipped_sensitive_not_permitted)
    }
}
