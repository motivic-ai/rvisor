use std::sync::Arc;

use rvisor_infra_ami::{BinaryVersion, MachineRegistry, VersionRolloutWindow};
use rvisor_protocol::WorkerId;

use crate::hook_chain::{
    BuiltinPlacementFallback, BurstPlacementContext, DEFAULT_POKC_K, Hook, HookChain,
    PlacementHardGuardrail,
};

use super::index::WorkerHardwareIndex;
use super::isolation::{AmiRolloutVersionHook, SensitiveNumaPoolHook};
use super::placement::{GpuAffinityScarcityHook, MachinePerfTierHook, RegionLocalityHook};

/// Configuration for [`build_production_placement_chain`].
#[derive(Clone, Debug)]
pub struct ProductionPlacementConfig {
    pub index: Arc<WorkerHardwareIndex>,
    pub registry: Arc<MachineRegistry>,
    pub rollout_window: VersionRolloutWindow,
    pub target_version: BinaryVersion,
    pub strict_gpu_isolation: bool,
    pub strict_region: bool,
    pub pokc_k: usize,
    pub cpu_class: Option<String>,
    pub min_cpu_perf_milli: u32,
    pub required_cpu_caps_mask: u64,
}

impl ProductionPlacementConfig {
    /// Creates a production placement configuration using [`MachineRegistry::builtin`],
    /// `rollout_window.current()` as `target_version`, soft GPU/region fallback,
    /// and [`DEFAULT_POKC_K`] spread.
    pub fn new(index: Arc<WorkerHardwareIndex>, rollout_window: VersionRolloutWindow) -> Self {
        Self {
            index,
            registry: Arc::new(MachineRegistry::builtin()),
            rollout_window,
            target_version: rollout_window.current(),
            strict_gpu_isolation: false,
            strict_region: false,
            pokc_k: DEFAULT_POKC_K,
            cpu_class: None,
            min_cpu_perf_milli: 0,
            required_cpu_caps_mask: 0,
        }
    }

    /// Overrides the [`MachineRegistry`] used by [`MachinePerfTierHook`].
    pub fn with_registry(mut self, registry: Arc<MachineRegistry>) -> Self {
        self.registry = registry;
        self
    }

    /// Overrides the preferred target [`BinaryVersion`] inside `rollout_window`.
    pub const fn with_target_version(mut self, target_version: BinaryVersion) -> Self {
        self.target_version = target_version;
        self
    }

    /// Sets `strict_gpu_isolation` on [`GpuAffinityScarcityHook`].
    pub const fn with_strict_gpu_isolation(mut self, strict: bool) -> Self {
        self.strict_gpu_isolation = strict;
        self
    }

    /// Sets `strict_region` on [`RegionLocalityHook`].
    pub const fn with_strict_region(mut self, strict: bool) -> Self {
        self.strict_region = strict;
        self
    }

    /// Sets the `Po(k)C` spread factor `k` on [`BuiltinPlacementFallback`].
    pub const fn with_pokc_k(mut self, pokc_k: usize) -> Self {
        self.pokc_k = pokc_k;
        self
    }

    /// Sets a symbolic `cpu_class` floor on [`MachinePerfTierHook`].
    pub fn with_cpu_class(mut self, cpu_class: impl Into<String>) -> Self {
        self.cpu_class = Some(cpu_class.into());
        self
    }

    /// Sets a minimum `cpu_perf_score` floor (in milli-units) on [`MachinePerfTierHook`].
    pub const fn with_min_cpu_perf_milli(mut self, min_cpu_perf_milli: u32) -> Self {
        self.min_cpu_perf_milli = min_cpu_perf_milli;
        self
    }

    /// Sets a required CPU capability bitmask on [`MachinePerfTierHook`].
    pub const fn with_required_cpu_caps_mask(mut self, mask: u64) -> Self {
        self.required_cpu_caps_mask |= mask;
        self
    }
}

/// Builds the production placement [`HookChain`] wired with
/// [`PlacementHardGuardrail`], [`BuiltinPlacementFallback`], and the ordered
/// built-in policy hooks:
///
/// 1. [`SensitiveNumaPoolHook`]
/// 2. [`AmiRolloutVersionHook`]
/// 3. [`MachinePerfTierHook`]
/// 4. [`GpuAffinityScarcityHook`]
/// 5. [`RegionLocalityHook`]
pub fn build_production_placement_chain(
    config: ProductionPlacementConfig,
) -> HookChain<BurstPlacementContext, Option<WorkerId>> {
    let sensitive_hook = Arc::new(SensitiveNumaPoolHook::new(Arc::clone(&config.index)));
    let rollout_hook = Arc::new(AmiRolloutVersionHook::new(
        config.rollout_window,
        config.target_version,
        Arc::clone(&config.index),
    ));

    let mut perf_tier_hook = MachinePerfTierHook::new(config.registry, Arc::clone(&config.index))
        .with_min_cpu_perf_milli(config.min_cpu_perf_milli)
        .with_required_cpu_caps_mask(config.required_cpu_caps_mask);
    if let Some(cpu_class) = config.cpu_class {
        perf_tier_hook = perf_tier_hook.with_cpu_class(cpu_class);
    }
    let perf_tier_hook = Arc::new(perf_tier_hook);

    let gpu_hook = Arc::new(GpuAffinityScarcityHook::new(
        Arc::clone(&config.index),
        config.strict_gpu_isolation,
    ));
    let region_hook = Arc::new(RegionLocalityHook::new(config.index, config.strict_region));

    let hooks: Vec<Arc<dyn Hook<BurstPlacementContext, Option<WorkerId>>>> = vec![
        sensitive_hook,
        rollout_hook,
        perf_tier_hook,
        gpu_hook,
        region_hook,
    ];

    HookChain::new(
        hooks,
        Arc::new(BuiltinPlacementFallback {
            pokc_k: config.pokc_k,
        }),
        Arc::new(PlacementHardGuardrail),
    )
}
