//! Ordered multi-region placement fallback planner (`#2902`).
//!
//! Combines replicated region health state from [`crate::RegionBlackoutCoordinator`],
//! operator cordons, and live [`rvisor_infra_membership::RegionCapacitySnapshot`]s to
//! select the highest-priority eligible region for new placements with a complete audit trail.

pub mod planner;
pub mod policy;

#[cfg(test)]
mod tests;

pub use planner::{MultiRegionFallbackPlanner, pack_region_shard_id};
pub use policy::{
    FallbackAttempt, FallbackDecision, MAX_ORDERED_REGIONS, RegionFallbackStats,
    RegionPlacementDemand, RegionPreference, RegionPreferenceError, RegionSkipReason,
};
