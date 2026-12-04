//! Multi-region blackout awareness for `rvisor-infra-autoscaler`.
//!
//! Consumes replicated [`RegionStatusEvent`] / [`RegionStatusRecord`] updates from
//! `rvisor-infra-membership` (`RegionState::{Healthy, Degraded, Blackout, Recovering}`) so the
//! autoscaler:
//! - Pauses all new scale-up launches in [`RegionState::Blackout`] regions.
//! - Dampens/caps local scale-up in [`RegionState::Degraded`] regions while routing the
//!   remainder to healthy spillover regions.
//! - Computes deterministic spillover capacity for healthy fallback regions with per-tick
//!   blast-radius caps (`max_spillover_per_tick`) and surfaces unmet demand when all fallback
//!   targets are unavailable or saturated.
//! - Gradually ramps local scale-up in [`RegionState::Recovering`] before resuming 100% upon
//!   [`RegionState::Healthy`].
//! - Enforces blackout provisioning blocks right at the [`CloudDriver::launch_fleet`] boundary
//!   via [`RegionBlackoutCloudGuard`] while always allowing `list_instances`, `quotas`, and
//!   `terminate_instances`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard};

use rvisor_infra_membership::{
    MembershipEvent, RegionState, RegionStatusEvent, RegionStatusRecord,
};

use crate::fleet_cloud::{
    Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, MachineCatalogEntry, SystemClock,
};

/// Basis-point denominator (`10_000` bps = 100%).
pub const BPS_SCALE: u32 = 10_000;

/// Default local scale-up cap during [`RegionState::Degraded`] (`5_000` bps = 50%).
pub const DEFAULT_DEGRADED_SCALE_CAP_BPS: u32 = 5_000;

/// Default gradual ramp-up cap during [`RegionState::Recovering`] (`5_000` bps = 50%).
pub const DEFAULT_RECOVERING_SCALE_CAP_BPS: u32 = 5_000;

/// Default spillover multiplier for a [`RegionState::Blackout`] region (`10_000` bps = 100%).
pub const DEFAULT_BLACKOUT_SPILLOVER_FACTOR_BPS: u32 = 10_000;

/// Default hard per-tick cap on spillover instances launched into any single target region.
pub const DEFAULT_MAX_SPILLOVER_PER_TICK: u32 = 100;

/// Policy controlling per-region blackout suppression, degraded/recovering scale-up caps, and
/// cross-region spillover routing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionScalingPolicy {
    /// Ordered healthy fallback target regions for each source region
    /// (e.g. `"us-west" -> ["us-east", "eu-west"]`).
    pub spillover_targets: BTreeMap<String, Vec<String>>,
    /// Local scale-up cap in basis points during [`RegionState::Degraded`] (default `5_000` = 50%).
    /// Uncapped local remainder is routed to healthy spillover targets.
    pub degraded_scale_cap_bps: u32,
    /// Gradual local ramp-up cap in basis points during [`RegionState::Recovering`]
    /// (default `5_000` = 50%), without emergency blackout surge.
    pub recovering_scale_cap_bps: u32,
    /// Spillover multiplier in basis points for a [`RegionState::Blackout`] region
    /// (default `10_000` = 100%; e.g. `12_000` = 1.2x surge pre-warming).
    pub blackout_spillover_factor_bps: u32,
    /// Hard blast-radius cap on total spillover instances directed into any single target region
    /// within one planning tick.
    pub max_spillover_per_tick: u32,
}

impl Default for RegionScalingPolicy {
    fn default() -> Self {
        Self {
            spillover_targets: BTreeMap::new(),
            degraded_scale_cap_bps: DEFAULT_DEGRADED_SCALE_CAP_BPS,
            recovering_scale_cap_bps: DEFAULT_RECOVERING_SCALE_CAP_BPS,
            blackout_spillover_factor_bps: DEFAULT_BLACKOUT_SPILLOVER_FACTOR_BPS,
            max_spillover_per_tick: DEFAULT_MAX_SPILLOVER_PER_TICK,
        }
    }
}

impl RegionScalingPolicy {
    /// Register ordered spillover target regions for `source_region`.
    pub fn with_spillover_targets(
        mut self,
        source_region: impl Into<String>,
        targets: Vec<String>,
    ) -> Self {
        self.spillover_targets.insert(source_region.into(), targets);
        self
    }
}

/// Last accepted health state and epoch tracked for a region.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionHealthEntry {
    pub state: RegionState,
    pub epoch: u64,
    /// Timestamp carried by the originating [`RegionStatusEvent`] / [`RegionStatusRecord`].
    pub event_updated_at_unix_ms: u64,
    /// Local [`Clock`] timestamp when this transition was observed by [`RegionBlackoutScaler`].
    pub observed_at_unix_ms: u64,
    pub reason: String,
}

/// Outcome returned by [`RegionBlackoutScaler::apply_event`] and
/// [`RegionBlackoutScaler::apply_record`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegionScalerTransition {
    /// Event passed monotonic epoch fencing and updated the tracked region state.
    Applied {
        region: String,
        previous: RegionState,
        current: RegionState,
        epoch: u64,
    },
    /// Event was ignored because its epoch was stale or a duplicate of the current epoch.
    IgnoredStale {
        region: String,
        event_epoch: u64,
        current_epoch: u64,
    },
}

impl RegionScalerTransition {
    /// Returns `true` if the transition was applied.
    pub const fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }
}

/// Why instances were spilled over from `from_region` to `to_region`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SpilloverReason {
    /// Source region is in [`RegionState::Blackout`].
    RegionBlackout,
    /// Source region is in [`RegionState::Degraded`] and local scale-up was capped.
    RegionDegraded,
}

/// One deterministic spillover allocation from an impaired region to a healthy fallback region.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpilloverAllocation {
    pub from_region: String,
    pub to_region: String,
    pub instances: u32,
    pub reason: SpilloverReason,
}

/// Deterministic regional launch plan produced by [`RegionBlackoutScaler::plan_regional_launches`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RegionalLaunchPlan {
    /// Adjusted launch count per region (`0` for every [`RegionState::Blackout`] region).
    pub launches_by_region: BTreeMap<String, u32>,
    /// All [`RegionState::Blackout`] regions whose local demand was suppressed.
    pub paused_regions: Vec<String>,
    /// Ordered spillover allocations routed to [`RegionState::Healthy`] fallback regions.
    pub spillover_routes: Vec<SpilloverAllocation>,
    /// Spillover demand that could not be placed because all fallback targets were unavailable
    /// (not `Healthy`) or saturated by `max_spillover_per_tick`.
    pub unmet_demand: BTreeMap<String, u32>,
}

/// Cumulative observability counters tracked by [`RegionBlackoutScaler`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RegionBlackoutStats {
    pub events_applied: u64,
    pub stale_events_ignored: u64,
    pub blackouts_entered: u64,
    pub recoveries_completed: u64,
}

/// Pure sans-I/O regional blackout state machine and deterministic spillover capacity planner.
pub struct RegionBlackoutScaler {
    policy: RegionScalingPolicy,
    clock: Arc<dyn Clock>,
    regions: BTreeMap<String, RegionHealthEntry>,
    stats: RegionBlackoutStats,
}

impl fmt::Debug for RegionBlackoutScaler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegionBlackoutScaler")
            .field("policy", &self.policy)
            .field("regions", &self.regions)
            .field("stats", &self.stats)
            .finish()
    }
}

impl RegionBlackoutScaler {
    /// Construct a [`RegionBlackoutScaler`] with an injectable [`Clock`].
    pub fn new(policy: RegionScalingPolicy, clock: Arc<dyn Clock>) -> Self {
        Self {
            policy,
            clock,
            regions: BTreeMap::new(),
            stats: RegionBlackoutStats::default(),
        }
    }

    /// Construct a [`RegionBlackoutScaler`] backed by [`SystemClock`].
    pub fn with_system_clock(policy: RegionScalingPolicy) -> Self {
        Self::new(policy, Arc::new(SystemClock))
    }

    /// Borrow the active [`RegionScalingPolicy`].
    pub fn policy(&self) -> &RegionScalingPolicy {
        &self.policy
    }

    /// Replace the active [`RegionScalingPolicy`].
    pub fn set_policy(&mut self, policy: RegionScalingPolicy) {
        self.policy = policy;
    }

    /// Snapshot cumulative counters.
    pub const fn stats(&self) -> RegionBlackoutStats {
        self.stats
    }

    /// Apply a [`RegionStatusEvent`] from `rvisor-infra-membership` with strict monotonic
    /// per-region `epoch` fencing (stale and duplicate epochs are ignored idempotently).
    pub fn apply_event(&mut self, event: &RegionStatusEvent) -> RegionScalerTransition {
        self.apply_transition(
            &event.region_id,
            event.previous_state,
            event.state,
            event.epoch,
            event.updated_at_unix_ms,
            &event.reason,
        )
    }

    /// Apply a replicated [`RegionStatusRecord`] snapshot (e.g. from initial membership sync)
    /// using the same monotonic `epoch` fencing as [`Self::apply_event`].
    pub fn apply_record(&mut self, record: &RegionStatusRecord) -> RegionScalerTransition {
        self.apply_transition(
            &record.region_id,
            None,
            record.state,
            record.epoch,
            record.updated_at_unix_ms,
            &record.reason,
        )
    }

    /// Convenience helper that applies [`MembershipEvent::RegionStatusChanged`] and ignores
    /// unrelated membership events.
    pub fn apply_membership_event(
        &mut self,
        event: &MembershipEvent,
    ) -> Option<RegionScalerTransition> {
        match event {
            MembershipEvent::RegionStatusChanged(region_event) => {
                Some(self.apply_event(region_event))
            }
            _ => None,
        }
    }

    fn apply_transition(
        &mut self,
        region_id: &str,
        event_previous: Option<RegionState>,
        next_state: RegionState,
        epoch: u64,
        updated_at_unix_ms: u64,
        reason: &str,
    ) -> RegionScalerTransition {
        if let Some(existing) = self.regions.get(region_id)
            && epoch <= existing.epoch
        {
            self.stats.stale_events_ignored = self.stats.stale_events_ignored.saturating_add(1);
            return RegionScalerTransition::IgnoredStale {
                region: region_id.to_owned(),
                event_epoch: epoch,
                current_epoch: existing.epoch,
            };
        }

        let previous = self
            .regions
            .get(region_id)
            .map(|entry| entry.state)
            .or(event_previous)
            .unwrap_or(RegionState::Healthy);

        let observed_at_unix_ms = self.clock.now_unix_ms();
        self.regions.insert(
            region_id.to_owned(),
            RegionHealthEntry {
                state: next_state,
                epoch,
                event_updated_at_unix_ms: updated_at_unix_ms,
                observed_at_unix_ms,
                reason: reason.to_owned(),
            },
        );

        self.stats.events_applied = self.stats.events_applied.saturating_add(1);
        if previous != RegionState::Blackout && next_state == RegionState::Blackout {
            self.stats.blackouts_entered = self.stats.blackouts_entered.saturating_add(1);
        }
        if previous == RegionState::Recovering && next_state == RegionState::Healthy {
            self.stats.recoveries_completed = self.stats.recoveries_completed.saturating_add(1);
        }

        RegionScalerTransition::Applied {
            region: region_id.to_owned(),
            previous,
            current: next_state,
            epoch,
        }
    }

    /// Current tracked [`RegionState`] for `region` (untracked regions default to
    /// [`RegionState::Healthy`]).
    pub fn region_state(&self, region: &str) -> RegionState {
        self.regions
            .get(region)
            .map(|entry| entry.state)
            .unwrap_or(RegionState::Healthy)
    }

    /// Last accepted monotonic `epoch` for `region`, if any event has been applied.
    pub fn region_epoch(&self, region: &str) -> Option<u64> {
        self.regions.get(region).map(|entry| entry.epoch)
    }

    /// Full tracked [`RegionHealthEntry`] for `region`, if any event has been applied.
    pub fn region_entry(&self, region: &str) -> Option<&RegionHealthEntry> {
        self.regions.get(region)
    }

    /// Borrow all tracked regional health entries keyed by region ID.
    pub fn all_regions(&self) -> &BTreeMap<String, RegionHealthEntry> {
        &self.regions
    }

    /// Returns `false` if and only if `region` is currently in [`RegionState::Blackout`].
    pub fn is_provisioning_allowed(&self, region: &str) -> bool {
        self.region_state(region) != RegionState::Blackout
    }

    /// Deterministically plan per-region instance launches given desired demand per region.
    ///
    /// - [`RegionState::Healthy`]: keeps 100% of local demand.
    /// - [`RegionState::Degraded`]: caps local scale-up to
    ///   `ceil(demand * degraded_scale_cap_bps / 10_000)` and routes the remainder to the first
    ///   [`RegionState::Healthy`] spillover targets (respecting `max_spillover_per_tick`).
    /// - [`RegionState::Blackout`]: sets local scale-up strictly to `0`, records the region in
    ///   `paused_regions`, and redirects `ceil(demand * blackout_spillover_factor_bps / 10_000)`
    ///   across [`RegionState::Healthy`] spillover targets (skipping any target that is itself
    ///   not `Healthy`, and respecting `max_spillover_per_tick` per target).
    /// - [`RegionState::Recovering`]: caps local scale-up to
    ///   `ceil(demand * recovering_scale_cap_bps / 10_000)` without emergency blackout spillover.
    pub fn plan_regional_launches(
        &self,
        demand_by_region: &BTreeMap<String, u32>,
    ) -> RegionalLaunchPlan {
        let mut plan = RegionalLaunchPlan::default();
        let mut spillover_used_by_target: BTreeMap<String, u32> = BTreeMap::new();

        for (region, &demand) in demand_by_region {
            let state = self.region_state(region);

            if demand == 0 {
                plan.launches_by_region.entry(region.clone()).or_insert(0);
                continue;
            }

            match state {
                RegionState::Healthy => {
                    let entry = plan.launches_by_region.entry(region.clone()).or_insert(0);
                    *entry = entry.saturating_add(demand);
                }
                RegionState::Degraded => {
                    let local =
                        ceil_mul_bps(demand, self.policy.degraded_scale_cap_bps).min(demand);
                    let entry = plan.launches_by_region.entry(region.clone()).or_insert(0);
                    *entry = entry.saturating_add(local);

                    let remainder = demand.saturating_sub(local);
                    if remainder > 0 {
                        self.route_spillover(
                            region,
                            remainder,
                            SpilloverReason::RegionDegraded,
                            &mut spillover_used_by_target,
                            &mut plan,
                        );
                    }
                }
                RegionState::Blackout => {
                    plan.launches_by_region.entry(region.clone()).or_insert(0);
                    plan.paused_regions.push(region.clone());

                    let spillover_demand =
                        ceil_mul_bps(demand, self.policy.blackout_spillover_factor_bps);
                    if spillover_demand > 0 {
                        self.route_spillover(
                            region,
                            spillover_demand,
                            SpilloverReason::RegionBlackout,
                            &mut spillover_used_by_target,
                            &mut plan,
                        );
                    }
                }
                RegionState::Recovering => {
                    let local =
                        ceil_mul_bps(demand, self.policy.recovering_scale_cap_bps).min(demand);
                    let entry = plan.launches_by_region.entry(region.clone()).or_insert(0);
                    *entry = entry.saturating_add(local);
                }
            }
        }

        plan
    }

    fn route_spillover(
        &self,
        from_region: &str,
        mut remaining: u32,
        reason: SpilloverReason,
        spillover_used_by_target: &mut BTreeMap<String, u32>,
        plan: &mut RegionalLaunchPlan,
    ) {
        if let Some(targets) = self.policy.spillover_targets.get(from_region) {
            for target in targets {
                if remaining == 0 {
                    break;
                }
                if target == from_region {
                    continue;
                }
                // Never spill into Blackout, Degraded, or Recovering regions.
                if self.region_state(target) != RegionState::Healthy {
                    continue;
                }

                let used = spillover_used_by_target.get(target).copied().unwrap_or(0);
                let headroom = self.policy.max_spillover_per_tick.saturating_sub(used);
                if headroom == 0 {
                    continue;
                }

                let alloc = remaining.min(headroom);
                spillover_used_by_target.insert(target.clone(), used.saturating_add(alloc));
                let target_launches = plan.launches_by_region.entry(target.clone()).or_insert(0);
                *target_launches = target_launches.saturating_add(alloc);

                plan.spillover_routes.push(SpilloverAllocation {
                    from_region: from_region.to_owned(),
                    to_region: target.clone(),
                    instances: alloc,
                    reason,
                });
                remaining = remaining.saturating_sub(alloc);
            }
        }

        if remaining > 0 {
            let unmet = plan.unmet_demand.entry(from_region.to_owned()).or_insert(0);
            *unmet = unmet.saturating_add(remaining);
        }
    }

    /// Convenience helper combining [`Self::plan_regional_launches`] and [`plan_fleet_requests`].
    pub fn plan_fleet_requests(
        &self,
        demand_by_region: &BTreeMap<String, u32>,
        templates_by_region: &BTreeMap<String, FleetLaunchRequest>,
    ) -> (RegionalLaunchPlan, Vec<(String, FleetLaunchRequest)>) {
        let plan = self.plan_regional_launches(demand_by_region);
        let requests = plan_fleet_requests(&plan, templates_by_region);
        (plan, requests)
    }
}

/// Convert a [`RegionalLaunchPlan`] and per-region [`FleetLaunchRequest`] templates into concrete
/// `(region, FleetLaunchRequest)` pairs ready for per-region [`CloudDriver`] /
/// `BurstingCloudRouter` execution.
///
/// Regions with `0` planned launches (including all [`RegionState::Blackout`] regions) or without
/// a matching template are omitted.
pub fn plan_fleet_requests(
    plan: &RegionalLaunchPlan,
    templates_by_region: &BTreeMap<String, FleetLaunchRequest>,
) -> Vec<(String, FleetLaunchRequest)> {
    let mut requests = Vec::new();
    for (region, &count) in &plan.launches_by_region {
        if count == 0 {
            continue;
        }
        let Some(template) = templates_by_region.get(region) else {
            continue;
        };
        let mut req = template.clone();
        req.target_count = count;
        req.region = region.clone();
        requests.push((region.clone(), req));
    }
    requests
}

/// [`CloudDriver`] wrapper enforcing [`RegionBlackoutScaler::is_provisioning_allowed`] at the
/// [`CloudDriver::launch_fleet`] boundary.
///
/// While a region is in [`RegionState::Blackout`], `launch_fleet` is rejected immediately with
/// [`CloudError::ProviderUnavailable`] without invoking the underlying driver.
/// `list_instances`, `quotas`, `catalog`, and `terminate_instances` are ALWAYS permitted so
/// drain, reconciliation, and cleanup continue uninterrupted during a blackout.
pub struct RegionBlackoutCloudGuard<D: CloudDriver> {
    inner: D,
    scaler: Arc<RwLock<RegionBlackoutScaler>>,
    blocked_launches: AtomicU64,
}

impl<D: CloudDriver + fmt::Debug> fmt::Debug for RegionBlackoutCloudGuard<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegionBlackoutCloudGuard")
            .field("inner", &self.inner)
            .field("blocked_launches", &self.blocked_launches())
            .finish()
    }
}

impl<D: CloudDriver> RegionBlackoutCloudGuard<D> {
    /// Wrap `inner` with live blackout enforcement backed by `scaler`.
    pub fn new(inner: D, scaler: Arc<RwLock<RegionBlackoutScaler>>) -> Self {
        Self {
            inner,
            scaler,
            blocked_launches: AtomicU64::new(0),
        }
    }

    /// Borrow the wrapped [`CloudDriver`].
    pub fn inner(&self) -> &D {
        &self.inner
    }

    /// Unwrap and return the inner [`CloudDriver`].
    pub fn into_inner(self) -> D {
        self.inner
    }

    /// Borrow the shared [`RegionBlackoutScaler`].
    pub fn scaler(&self) -> &Arc<RwLock<RegionBlackoutScaler>> {
        &self.scaler
    }

    /// Number of [`CloudDriver::launch_fleet`] calls blocked due to region blackout.
    pub fn blocked_launches(&self) -> u64 {
        self.blocked_launches.load(Ordering::Relaxed)
    }

    fn read_scaler(&self) -> RwLockReadGuard<'_, RegionBlackoutScaler> {
        self.scaler
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<D: CloudDriver> CloudDriver for RegionBlackoutCloudGuard<D> {
    fn provider(&self) -> &str {
        self.inner.provider()
    }

    fn region(&self) -> &str {
        self.inner.region()
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        self.inner.list_instances()
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        self.inner.catalog()
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        self.inner.quotas()
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        let driver_region = self.inner.region();
        let blocked_region = {
            let guard = self.read_scaler();
            if !guard.is_provisioning_allowed(driver_region) {
                Some(driver_region.to_owned())
            } else if !guard.is_provisioning_allowed(&req.region) {
                Some(req.region.clone())
            } else {
                None
            }
        };

        if let Some(region) = blocked_region {
            self.blocked_launches.fetch_add(1, Ordering::Relaxed);
            return Err(CloudError::ProviderUnavailable(format!(
                "provisioning paused: region `{region}` is in blackout"
            )));
        }

        self.inner.launch_fleet(req)
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        self.inner.terminate_instances(ids)
    }
}

const fn ceil_mul_bps(amount: u32, bps: u32) -> u32 {
    if amount == 0 || bps == 0 {
        return 0;
    }
    let num = (amount as u64).saturating_mul(bps as u64);
    let ceiled = num.div_ceil(BPS_SCALE as u64);
    if ceiled > u32::MAX as u64 {
        u32::MAX
    } else {
        ceiled as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet_cloud::ManualClock;

    #[test]
    fn ceil_mul_bps_handles_rounding_and_zeroes() {
        assert_eq!(ceil_mul_bps(0, 10_000), 0);
        assert_eq!(ceil_mul_bps(10, 0), 0);
        assert_eq!(ceil_mul_bps(10, 5_000), 5);
        assert_eq!(ceil_mul_bps(3, 5_000), 2);
        assert_eq!(ceil_mul_bps(1, 1), 1);
        assert_eq!(ceil_mul_bps(10, 12_000), 12);
        assert_eq!(ceil_mul_bps(1, 12_000), 2);
    }

    #[test]
    fn untracked_region_defaults_to_healthy_and_allows_provisioning() {
        let clock = Arc::new(ManualClock::new(1_000));
        let scaler = RegionBlackoutScaler::new(RegionScalingPolicy::default(), clock);
        assert_eq!(scaler.region_state("us-east-1"), RegionState::Healthy);
        assert_eq!(scaler.region_epoch("us-east-1"), None);
        assert!(scaler.is_provisioning_allowed("us-east-1"));
    }

    #[test]
    fn apply_record_and_membership_event_share_epoch_fencing() {
        let clock = Arc::new(ManualClock::new(5_000));
        let mut scaler = RegionBlackoutScaler::new(RegionScalingPolicy::default(), clock.clone());

        let t1 = scaler.apply_record(&RegionStatusRecord {
            region_id: "us-west-2".into(),
            state: RegionState::Degraded,
            epoch: 2,
            updated_at_unix_ms: 4_500,
            reason: "snapshot sync".into(),
        });
        assert_eq!(
            t1,
            RegionScalerTransition::Applied {
                region: "us-west-2".into(),
                previous: RegionState::Healthy,
                current: RegionState::Degraded,
                epoch: 2,
            }
        );
        assert_eq!(
            scaler
                .region_entry("us-west-2")
                .unwrap()
                .observed_at_unix_ms,
            5_000
        );

        clock.advance_ms(250);
        let t2 = scaler.apply_membership_event(&MembershipEvent::RegionStatusChanged(
            RegionStatusEvent {
                region_id: "us-west-2".into(),
                previous_state: Some(RegionState::Degraded),
                state: RegionState::Blackout,
                epoch: 3,
                updated_at_unix_ms: 5_200,
                reason: "outage".into(),
            },
        ));
        assert_eq!(
            t2,
            Some(RegionScalerTransition::Applied {
                region: "us-west-2".into(),
                previous: RegionState::Degraded,
                current: RegionState::Blackout,
                epoch: 3,
            })
        );
        assert!(!scaler.is_provisioning_allowed("us-west-2"));
        assert_eq!(
            scaler
                .region_entry("us-west-2")
                .unwrap()
                .observed_at_unix_ms,
            5_250
        );
    }
}
