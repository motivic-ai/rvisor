//! Multi-cloud bursting router ([`BurstingCloudRouter`]) implementing [`CloudDriver`].
//!
//! Routes fleet launches across priority-ordered compute tiers (e.g. reserved bare metal ->
//! primary cloud spot -> burst cloud spot -> on-demand) with:
//! - Deterministic per-tier failure cooldowns driven by [`Clock`]
//! - Partial-fill spillover (`remaining = target_count - launched`)
//! - Cost-multiplier ceiling (`max_cost_multiplier_bps`)
//! - Workload sensitivity isolation (`allow_sensitive_bursting` / `allow_sensitive`)
//! - Ownership tracking for targeted `terminate_instances` and cross-tier `list_instances`

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::fleet_cloud::{
    CapacityType, Clock, CloudDriver, CloudError, CloudInstance, CloudQuota, FleetLaunchRequest,
    FleetLaunchResult, MachineCatalogEntry, QuotaLimit,
};

/// Default cost ceiling multiplier in basis points (`30_000` = 3.0x baseline).
pub const DEFAULT_MAX_COST_MULTIPLIER_BPS: u32 = 30_000;

/// Default per-tier cooldown duration after capacity, quota, or rate-limit errors (60s).
pub const DEFAULT_FAILURE_COOLDOWN_MS: u64 = 60_000;

/// Classification of a bursting tier in [`BurstingCloudRouter`].
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum BurstTierKind {
    BareMetal,
    PrimaryCloudSpot,
    PrimaryCloudOnDemand,
    BurstCloudSpot,
    BurstCloudOnDemand,
    Custom(String),
}

impl BurstTierKind {
    /// Resolve the effective [`CapacityType`] to request from a tier of this kind.
    pub fn effective_capacity_type(&self, requested: CapacityType) -> CapacityType {
        match self {
            Self::BareMetal => CapacityType::ReservedBareMetal,
            Self::PrimaryCloudSpot | Self::BurstCloudSpot => CapacityType::Spot,
            Self::PrimaryCloudOnDemand | Self::BurstCloudOnDemand => CapacityType::OnDemand,
            Self::Custom(_) => requested,
        }
    }
}

/// Policy governing spillover, cost ceilings, sensitivity isolation, and failure cooldowns in
/// [`BurstingCloudRouter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BurstingPolicy {
    /// Maximum allowed unit cost in basis points relative to the baseline cost (`10_000` = 1.0x,
    /// `30_000` = 3.0x). Set to `0` to disable cost ceiling enforcement.
    pub max_cost_multiplier_bps: u32,
    /// Optional explicit baseline hourly cost in cents. When `None`, the router uses the minimum
    /// non-zero `unit_cost_cents_per_hr` across configured tiers.
    pub baseline_cost_cents_per_hr: Option<u32>,
    /// When `false` (default), sensitive launch requests never spill over beyond
    /// [`BurstTierKind::BareMetal`] or tiers with `allow_sensitive == true`.
    pub allow_sensitive_bursting: bool,
    /// Per-tier cooldown duration in milliseconds after `InsufficientCapacity`, `QuotaExceeded`,
    /// `RateLimited`, or zero-instance capacity exhaustion.
    pub failure_cooldown_ms: u64,
    /// When `true` (default), if a tier launches fewer instances than requested, immediately spill
    /// the remainder (`target_count - launched`) to subsequent eligible tiers.
    pub partial_fill_spillover: bool,
}

impl Default for BurstingPolicy {
    fn default() -> Self {
        Self {
            max_cost_multiplier_bps: DEFAULT_MAX_COST_MULTIPLIER_BPS,
            baseline_cost_cents_per_hr: None,
            allow_sensitive_bursting: false,
            failure_cooldown_ms: DEFAULT_FAILURE_COOLDOWN_MS,
            partial_fill_spillover: true,
        }
    }
}

/// Configuration for a single compute tier registered with [`BurstingCloudRouter`].
pub struct BurstTierConfig {
    /// Human-readable tier name (e.g. `"bare-metal"`, `"aws-spot"`, `"gcp-spot"`).
    pub name: String,
    /// Tier kind determining default capacity mapping and bare-metal sensitivity eligibility.
    pub kind: BurstTierKind,
    /// Whether this tier is permitted to host sensitive / dedicated-only workloads.
    pub allow_sensitive: bool,
    /// Reference hourly cost per instance in US cents (used for cost ceiling enforcement).
    pub unit_cost_cents_per_hr: u32,
    /// Priority order (lower values are tried first; ties preserve registration order).
    pub priority: u32,
    /// Concrete [`CloudDriver`] backing this tier.
    pub driver: Box<dyn CloudDriver>,
}

impl fmt::Debug for BurstTierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BurstTierConfig")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("allow_sensitive", &self.allow_sensitive)
            .field("unit_cost_cents_per_hr", &self.unit_cost_cents_per_hr)
            .field("priority", &self.priority)
            .field("provider", &self.driver.provider())
            .field("region", &self.driver.region())
            .finish()
    }
}

/// Per-tier routing counters tracked by [`BurstingCloudRouter`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TierStats {
    pub tier_name: String,
    pub attempts: u64,
    pub launched: u64,
    pub capacity_fallbacks: u64,
    pub quota_fallbacks: u64,
    pub cooldown_skips: u64,
    pub cost_skips: u64,
    pub sensitive_skips: u64,
}

/// Snapshot of [`BurstingCloudRouter`] observability counters across all tiers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BurstingStats {
    pub per_tier: Vec<TierStats>,
}

impl BurstingStats {
    /// Look up stats for tier index `idx` (in priority-sorted order).
    pub fn tier(&self, idx: usize) -> Option<&TierStats> {
        self.per_tier.get(idx)
    }

    /// Look up stats by tier name.
    pub fn tier_by_name(&self, name: &str) -> Option<&TierStats> {
        self.per_tier.iter().find(|t| t.tier_name == name)
    }

    /// Total launch attempts across all tiers.
    pub fn total_attempts(&self) -> u64 {
        self.per_tier.iter().map(|t| t.attempts).sum()
    }

    /// Total instances launched across all tiers.
    pub fn total_launched(&self) -> u64 {
        self.per_tier.iter().map(|t| t.launched).sum()
    }

    /// Total capacity fallbacks across all tiers.
    pub fn total_capacity_fallbacks(&self) -> u64 {
        self.per_tier.iter().map(|t| t.capacity_fallbacks).sum()
    }

    /// Total quota fallbacks across all tiers.
    pub fn total_quota_fallbacks(&self) -> u64 {
        self.per_tier.iter().map(|t| t.quota_fallbacks).sum()
    }

    /// Total cooldown skips across all tiers.
    pub fn total_cooldown_skips(&self) -> u64 {
        self.per_tier.iter().map(|t| t.cooldown_skips).sum()
    }

    /// Total cost-ceiling skips across all tiers.
    pub fn total_cost_skips(&self) -> u64 {
        self.per_tier.iter().map(|t| t.cost_skips).sum()
    }

    /// Total sensitivity skips across all tiers.
    pub fn total_sensitive_skips(&self) -> u64 {
        self.per_tier.iter().map(|t| t.sensitive_skips).sum()
    }
}

#[derive(Debug)]
struct RouterState {
    /// Per-tier cooldown expiration timestamp (Unix ms). `Some(ts)` means skip while `now < ts`.
    cooldown_until_ms: Vec<Option<u64>>,
    /// Per-tier routing counters.
    stats: Vec<TierStats>,
    /// Ownership map from `instance_id` -> priority-sorted tier index.
    instance_owners: BTreeMap<String, usize>,
}

/// Multi-cloud bursting router implementing [`CloudDriver`] across priority-ordered tiers.
pub struct BurstingCloudRouter {
    region: String,
    tiers: Vec<BurstTierConfig>,
    policy: BurstingPolicy,
    clock: Arc<dyn Clock>,
    merged_catalog: Vec<MachineCatalogEntry>,
    state: Mutex<RouterState>,
}

impl fmt::Debug for BurstingCloudRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BurstingCloudRouter")
            .field("region", &self.region)
            .field("tiers", &self.tiers)
            .field("policy", &self.policy)
            .finish()
    }
}

impl BurstingCloudRouter {
    /// Construct a [`BurstingCloudRouter`].
    ///
    /// Tiers are stably sorted by `priority` ascending (lowest priority number is attempted first).
    pub fn new(
        region: impl Into<String>,
        mut tiers: Vec<BurstTierConfig>,
        policy: BurstingPolicy,
        clock: Arc<dyn Clock>,
    ) -> Self {
        tiers.sort_by_key(|t| t.priority);

        let mut seen_machine_types = BTreeSet::new();
        let mut merged_catalog = Vec::new();
        for tier in &tiers {
            for entry in tier.driver.catalog() {
                if seen_machine_types.insert(entry.machine_type().to_owned()) {
                    merged_catalog.push(entry.clone());
                }
            }
        }

        let stats = tiers
            .iter()
            .map(|t| TierStats {
                tier_name: t.name.clone(),
                ..TierStats::default()
            })
            .collect();
        let cooldown_until_ms = vec![None; tiers.len()];

        Self {
            region: region.into(),
            tiers,
            policy,
            clock,
            merged_catalog,
            state: Mutex::new(RouterState {
                cooldown_until_ms,
                stats,
                instance_owners: BTreeMap::new(),
            }),
        }
    }

    /// Borrow the active [`BurstingPolicy`].
    pub fn policy(&self) -> &BurstingPolicy {
        &self.policy
    }

    /// Number of configured tiers.
    pub fn tier_count(&self) -> usize {
        self.tiers.len()
    }

    /// Priority-sorted tier names.
    pub fn tier_names(&self) -> Vec<String> {
        self.tiers.iter().map(|t| t.name.clone()).collect()
    }

    /// Snapshot of per-tier routing counters.
    pub fn stats(&self) -> BurstingStats {
        BurstingStats {
            per_tier: self.lock_state().stats.clone(),
        }
    }

    /// Returns `true` if tier `idx` is currently in failure cooldown according to `self.clock`.
    pub fn tier_in_cooldown(&self, idx: usize) -> bool {
        let now_ms = self.clock.now_unix_ms();
        self.lock_state()
            .cooldown_until_ms
            .get(idx)
            .and_then(|opt| *opt)
            .is_some_and(|until| now_ms < until)
    }

    /// Alias for [`CloudDriver::list_instances`].
    pub fn describe_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        self.list_instances()
    }

    /// Route a fleet launch across eligible tiers, optionally enforcing sensitivity isolation.
    ///
    /// When `sensitive == true` and `!policy.allow_sensitive_bursting`, tiers that are neither
    /// [`BurstTierKind::BareMetal`] nor marked `allow_sensitive = true` are skipped and never
    /// invoked.
    pub fn launch_fleet_with_sensitivity(
        &self,
        req: &FleetLaunchRequest,
        sensitive: bool,
    ) -> Result<FleetLaunchResult, CloudError> {
        if req.target_count == 0 {
            return Err(CloudError::InvalidRequest(
                "target_count must be > 0".to_owned(),
            ));
        }
        if req.candidate_machine_types.is_empty() {
            return Err(CloudError::InvalidRequest(
                "candidate_machine_types must not be empty".to_owned(),
            ));
        }
        if self.tiers.is_empty() {
            return Err(CloudError::InsufficientCapacity(
                "no bursting tiers configured".to_owned(),
            ));
        }

        let now_ms = self.clock.now_unix_ms();
        let baseline_cost = self.effective_baseline_cost();

        let mut remaining = req.target_count;
        let mut all_launched = Vec::new();
        let mut all_ice = Vec::new();
        let mut last_error: Option<CloudError> = None;
        let mut sensitive_skips_this_call = 0u32;
        let mut cost_skips_this_call = 0u32;
        let mut cooldown_skips_this_call = 0u32;

        for (idx, tier) in self.tiers.iter().enumerate() {
            if remaining == 0 {
                break;
            }

            // 1. Sensitivity gate.
            if sensitive
                && !self.policy.allow_sensitive_bursting
                && !tier.allow_sensitive
                && tier.kind != BurstTierKind::BareMetal
            {
                let mut st = self.lock_state();
                st.stats[idx].sensitive_skips = st.stats[idx].sensitive_skips.saturating_add(1);
                sensitive_skips_this_call = sensitive_skips_this_call.saturating_add(1);
                continue;
            }

            // 2. Cost multiplier ceiling gate.
            if self.policy.max_cost_multiplier_bps > 0
                && let Some(base) = baseline_cost
                && base > 0
                && tier.unit_cost_cents_per_hr > 0
            {
                let tier_scaled = u64::from(tier.unit_cost_cents_per_hr).saturating_mul(10_000);
                let ceiling_scaled =
                    u64::from(base).saturating_mul(u64::from(self.policy.max_cost_multiplier_bps));
                if tier_scaled > ceiling_scaled {
                    let mut st = self.lock_state();
                    st.stats[idx].cost_skips = st.stats[idx].cost_skips.saturating_add(1);
                    cost_skips_this_call = cost_skips_this_call.saturating_add(1);
                    continue;
                }
            }

            // 3. Deterministic failure cooldown gate.
            {
                let mut st = self.lock_state();
                if let Some(until) = st.cooldown_until_ms[idx] {
                    if now_ms < until {
                        st.stats[idx].cooldown_skips =
                            st.stats[idx].cooldown_skips.saturating_add(1);
                        cooldown_skips_this_call = cooldown_skips_this_call.saturating_add(1);
                        continue;
                    }
                    // Cooldown expired; clear it before attempting.
                    st.cooldown_until_ms[idx] = None;
                }
                st.stats[idx].attempts = st.stats[idx].attempts.saturating_add(1);
            }

            let tier_req = build_tier_request(tier, idx, req, remaining);

            match tier.driver.launch_fleet(&tier_req) {
                Ok(res) => {
                    let got = u32::try_from(res.launched.len()).unwrap_or(u32::MAX);
                    if got > 0 {
                        let mut st = self.lock_state();
                        st.stats[idx].launched =
                            st.stats[idx].launched.saturating_add(u64::from(got));
                        for inst in &res.launched {
                            st.instance_owners.insert(inst.instance_id.clone(), idx);
                        }
                    }
                    all_launched.extend(res.launched);
                    all_ice.extend(res.insufficient_capacity);
                    remaining = remaining.saturating_sub(got);

                    if got == 0 {
                        let mut st = self.lock_state();
                        st.stats[idx].capacity_fallbacks =
                            st.stats[idx].capacity_fallbacks.saturating_add(1);
                        if self.policy.failure_cooldown_ms > 0 {
                            st.cooldown_until_ms[idx] =
                                Some(now_ms.saturating_add(self.policy.failure_cooldown_ms));
                        }
                    } else if remaining > 0 {
                        if self.policy.partial_fill_spillover {
                            let mut st = self.lock_state();
                            st.stats[idx].capacity_fallbacks =
                                st.stats[idx].capacity_fallbacks.saturating_add(1);
                        } else {
                            break;
                        }
                    }
                }
                Err(err) => {
                    let mut st = self.lock_state();
                    match &err {
                        CloudError::InsufficientCapacity(_)
                        | CloudError::RateLimited(_)
                        | CloudError::ProviderUnavailable(_) => {
                            st.stats[idx].capacity_fallbacks =
                                st.stats[idx].capacity_fallbacks.saturating_add(1);
                            if self.policy.failure_cooldown_ms > 0 {
                                st.cooldown_until_ms[idx] =
                                    Some(now_ms.saturating_add(self.policy.failure_cooldown_ms));
                            }
                        }
                        CloudError::QuotaExceeded { .. } => {
                            st.stats[idx].quota_fallbacks =
                                st.stats[idx].quota_fallbacks.saturating_add(1);
                            if self.policy.failure_cooldown_ms > 0 {
                                st.cooldown_until_ms[idx] =
                                    Some(now_ms.saturating_add(self.policy.failure_cooldown_ms));
                            }
                        }
                        CloudError::RegionMismatch { .. }
                        | CloudError::UnknownMachineType(_)
                        | CloudError::InvalidRequest(_)
                        | CloudError::Internal(_) => {}
                    }
                    last_error = Some(err);
                }
            }
        }

        if !all_launched.is_empty() {
            return Ok(FleetLaunchResult {
                launched: all_launched,
                insufficient_capacity: all_ice,
            });
        }

        if sensitive && sensitive_skips_this_call > 0 {
            return Err(CloudError::InsufficientCapacity(format!(
                "sensitive launch blocked from spilling to {sensitive_skips_this_call} non-sensitive tier(s)"
            )));
        }
        if cost_skips_this_call > 0 && last_error.is_none() {
            return Err(CloudError::InsufficientCapacity(format!(
                "launch blocked: {cost_skips_this_call} remaining tier(s) exceeded cost multiplier ceiling ({} bps)",
                self.policy.max_cost_multiplier_bps
            )));
        }
        if let Some(err) = last_error {
            return Err(err);
        }
        if cooldown_skips_this_call > 0 {
            return Err(CloudError::InsufficientCapacity(format!(
                "all eligible tiers are in cooldown ({cooldown_skips_this_call} skipped)"
            )));
        }
        Err(CloudError::InsufficientCapacity(
            "no bursting tier could satisfy the launch request".to_owned(),
        ))
    }

    fn effective_baseline_cost(&self) -> Option<u32> {
        if let Some(explicit) = self.policy.baseline_cost_cents_per_hr {
            return Some(explicit);
        }
        self.tiers
            .iter()
            .map(|t| t.unit_cost_cents_per_hr)
            .filter(|&c| c > 0)
            .min()
    }

    fn lock_state(&self) -> MutexGuard<'_, RouterState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn build_tier_request(
    tier: &BurstTierConfig,
    tier_idx: usize,
    req: &FleetLaunchRequest,
    remaining: u32,
) -> FleetLaunchRequest {
    let tier_catalog = tier.driver.catalog();
    let candidate_machine_types = if tier_catalog.is_empty() {
        req.candidate_machine_types.clone()
    } else {
        let matching: Vec<String> = req
            .candidate_machine_types
            .iter()
            .filter(|mt| tier_catalog.iter().any(|e| e.machine_type() == *mt))
            .cloned()
            .collect();
        if matching.is_empty() {
            tier_catalog
                .iter()
                .map(|e| e.machine_type().to_owned())
                .collect()
        } else {
            matching
        }
    };

    let idempotency_token = if req.idempotency_token.is_empty() {
        String::new()
    } else {
        format!("{}-t{tier_idx}", req.idempotency_token)
    };

    FleetLaunchRequest {
        target_count: remaining,
        candidate_machine_types,
        capacity_type: tier.kind.effective_capacity_type(req.capacity_type),
        region: tier.driver.region().to_owned(),
        idempotency_token,
    }
}

impl CloudDriver for BurstingCloudRouter {
    fn provider(&self) -> &str {
        "bursting-router"
    }

    fn region(&self) -> &str {
        &self.region
    }

    fn list_instances(&self) -> Result<Vec<CloudInstance>, CloudError> {
        let mut all = Vec::new();
        for (idx, tier) in self.tiers.iter().enumerate() {
            let instances = tier.driver.list_instances()?;
            {
                let mut st = self.lock_state();
                for inst in &instances {
                    st.instance_owners.insert(inst.instance_id.clone(), idx);
                }
            }
            all.extend(instances);
        }
        Ok(all)
    }

    fn catalog(&self) -> &[MachineCatalogEntry] {
        &self.merged_catalog
    }

    fn quotas(&self) -> Result<CloudQuota, CloudError> {
        let mut agg = CloudQuota::default();
        for tier in &self.tiers {
            let q = tier.driver.quotas()?;
            agg.on_demand = add_quota_limits(agg.on_demand, q.on_demand);
            agg.spot = add_quota_limits(agg.spot, q.spot);
            for (fam, lim) in q.per_family_on_demand {
                let entry = agg.per_family_on_demand.entry(fam).or_default();
                *entry = add_quota_limits(*entry, lim);
            }
            for (fam, lim) in q.per_family_spot {
                let entry = agg.per_family_spot.entry(fam).or_default();
                *entry = add_quota_limits(*entry, lim);
            }
        }
        Ok(agg)
    }

    fn launch_fleet(&self, req: &FleetLaunchRequest) -> Result<FleetLaunchResult, CloudError> {
        self.launch_fleet_with_sensitivity(req, false)
    }

    fn terminate_instances(&self, ids: &[String]) -> Result<Vec<String>, CloudError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut by_tier: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        let mut unknown: Vec<String> = Vec::new();
        {
            let st = self.lock_state();
            for id in ids {
                if let Some(&tier_idx) = st.instance_owners.get(id) {
                    by_tier.entry(tier_idx).or_default().push(id.clone());
                } else {
                    unknown.push(id.clone());
                }
            }
        }

        let mut terminated = Vec::with_capacity(ids.len());

        for (tier_idx, tier_ids) in by_tier {
            if let Some(tier) = self.tiers.get(tier_idx) {
                let accepted = tier.driver.terminate_instances(&tier_ids)?;
                {
                    let mut st = self.lock_state();
                    for id in &accepted {
                        st.instance_owners.remove(id);
                    }
                }
                terminated.extend(accepted);
            }
        }

        if !unknown.is_empty() {
            let mut remaining_unknown: BTreeSet<String> = unknown.into_iter().collect();
            for tier in &self.tiers {
                if remaining_unknown.is_empty() {
                    break;
                }
                let probe: Vec<String> = remaining_unknown.iter().cloned().collect();
                let accepted = tier.driver.terminate_instances(&probe)?;
                for id in accepted {
                    remaining_unknown.remove(&id);
                    terminated.push(id);
                }
            }
        }

        Ok(terminated)
    }
}

fn add_quota_limits(a: QuotaLimit, b: QuotaLimit) -> QuotaLimit {
    QuotaLimit::new(
        a.remaining_vcpus.saturating_add(b.remaining_vcpus),
        a.remaining_instances.saturating_add(b.remaining_instances),
    )
}
