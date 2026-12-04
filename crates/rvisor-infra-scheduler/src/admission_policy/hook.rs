use std::cmp::Reverse;
use std::sync::Arc;

use rvisor_infra_ami::MachineRegistry;
use rvisor_protocol::{HostArch, WorkerId};
use sha2::{Digest, Sha256};

use crate::hook_chain::{BurstPlacementContext, Hook, HookVerdict};

use super::catalog::{JobPlacementRequirements, WorkerCatalogSnapshot};

/// Priority stage for built-in placement hooks registered in [`crate::hook_chain::HookChain`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum HookPriority {
    /// Hard filtering stage (runs ahead of scoring / fallback).
    Filter = 100,
    /// Deterministic scoring stage.
    Score = 200,
}

/// Deterministic integer score breakdown for a candidate worker evaluated by
/// [`AmiCatalogFilterHook`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CatalogScoredWorker {
    pub worker_id: WorkerId,
    /// Composite deterministic integer score (higher is better).
    pub score: u64,
    /// Fixed-point normalized CPU performance score in milli-units (`1.5` -> `1500`).
    pub cpu_perf_score_milli: u32,
    /// Effective hourly cost in millicents (`100_000` = $1.00/hr).
    pub hourly_cost_millicents: u64,
}

/// Computes the deterministic integer placement score from a verified worker's
/// `cpu_perf_score` and hourly cost in millicents.
///
/// Higher `cpu_perf_score` and lower `hourly_cost_millicents` strictly increase
/// the score. Uses pure `u128` integer arithmetic (zero wall-clock, zero `unsafe`).
#[inline]
pub fn compute_catalog_worker_score(
    cpu_perf_score: f32,
    hourly_cost_millicents: u64,
) -> (u64, u32) {
    let cpu_perf_score_milli = crate::constraint_hooks::perf_score_to_milli(cpu_perf_score);
    let denom = u128::from(hourly_cost_millicents.max(1));

    // Performance component: 1_000 points per milli-perf unit (1.5x -> 1_500_000).
    let perf_points = u128::from(cpu_perf_score_milli).saturating_mul(1_000);
    // Cost-efficiency component: cpu_perf_score_milli * 100_000_000 / hourly_cost_millicents.
    let cost_eff_points = u128::from(cpu_perf_score_milli).saturating_mul(100_000_000) / denom;

    let total = perf_points.saturating_add(cost_eff_points);
    let score = u64::try_from(total).unwrap_or(u64::MAX);
    (score, cpu_perf_score_milli)
}

/// Native Netfilter-style placement [`Hook`] that filters candidate workers
/// against a verified [`WorkerCatalogSnapshot`] + frozen [`MachineRegistry`]
/// and scores survivors deterministically by `cpu_perf_score` and cost-efficiency.
///
/// Registers directly into [`crate::hook_chain::HookChain<BurstPlacementContext, Option<WorkerId>>`]
/// and supports zero-downtime atomic hot-swap via [`crate::hook_chain::HookChainHandle`].
pub struct AmiCatalogFilterHook {
    id: String,
    priority: HookPriority,
    registry: Arc<MachineRegistry>,
    catalog: Arc<WorkerCatalogSnapshot>,
    requirements: JobPlacementRequirements,
    fingerprint: [u8; 32],
}

impl AmiCatalogFilterHook {
    /// Creates an [`AmiCatalogFilterHook`] using [`MachineRegistry::builtin`].
    pub fn new(
        catalog: Arc<WorkerCatalogSnapshot>,
        requirements: JobPlacementRequirements,
    ) -> Self {
        Self::with_registry(
            "ami_catalog_filter_hook",
            Arc::new(MachineRegistry::builtin()),
            catalog,
            requirements,
        )
    }

    /// Creates an [`AmiCatalogFilterHook`] with an explicit hook identifier and [`MachineRegistry`].
    pub fn with_registry(
        id: impl Into<String>,
        registry: Arc<MachineRegistry>,
        catalog: Arc<WorkerCatalogSnapshot>,
        requirements: JobPlacementRequirements,
    ) -> Self {
        let id = id.into();
        let priority = HookPriority::Filter;
        let fingerprint =
            compute_hook_fingerprint(&id, priority, &registry, &catalog, &requirements);
        Self {
            id,
            priority,
            registry,
            catalog,
            requirements,
            fingerprint,
        }
    }

    /// Priority stage of this hook (`HookPriority::Filter` by default).
    #[inline]
    pub const fn priority(&self) -> HookPriority {
        self.priority
    }

    /// Overrides the priority metadata of this hook.
    pub fn with_priority(mut self, priority: HookPriority) -> Self {
        self.priority = priority;
        self.fingerprint = compute_hook_fingerprint(
            &self.id,
            self.priority,
            &self.registry,
            &self.catalog,
            &self.requirements,
        );
        self
    }

    /// Returns the underlying [`WorkerCatalogSnapshot`].
    #[inline]
    pub fn catalog(&self) -> &Arc<WorkerCatalogSnapshot> {
        &self.catalog
    }

    /// Returns the configured [`JobPlacementRequirements`].
    #[inline]
    pub fn requirements(&self) -> &JobPlacementRequirements {
        &self.requirements
    }

    /// Filters `ctx.workers` against both [`WorkerCatalogSnapshot`] +
    /// [`JobPlacementRequirements`] and `ctx.constraints` hard feasibility,
    /// returning surviving workers sorted from best to worst deterministically.
    pub fn filter_and_score(&self, ctx: &BurstPlacementContext) -> Vec<CatalogScoredWorker> {
        let Ok(resolved) = self.requirements.resolve(&self.registry) else {
            return Vec::new();
        };

        let effective_sensitive = resolved.sensitive || ctx.constraints.sensitive;
        // Sensitive jobs must NEVER burst.
        if effective_sensitive && ctx.constraints.is_bursting() {
            return Vec::new();
        }

        // If requirements specify an arch, it must match ctx.constraints.arch.
        if let Some(req_arch) = resolved.required_arch
            && req_arch != ctx.constraints.arch
        {
            return Vec::new();
        }

        // Combine GPU requirements from hook requirements and job constraints.
        let effective_gpu_kind: Option<&str> = match (
            resolved.required_gpu_kind.as_deref(),
            ctx.constraints.gpu_kind.as_deref(),
        ) {
            (Some(a), Some(b)) if a != b => return Vec::new(),
            (Some(a), _) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let effective_gpu_count = resolved.min_gpu_count.max(ctx.constraints.gpu_count);
        if effective_gpu_count > 0 && ctx.constraints.gpu_exact_class.is_some() {
            return Vec::new();
        }

        let effective_min_perf = resolved
            .min_cpu_perf_score
            .max(ctx.constraints.min_cpu_perf_score);
        let effective_caps = resolved.required_cpu_caps | ctx.constraints.cpu_caps;

        let mut scored = Vec::new();

        for worker in &ctx.workers {
            let wid = worker.profile.worker_id;

            // Only workers verified and admitted into the catalog snapshot are eligible.
            let Some(verified) = self.catalog.get(wid) else {
                continue;
            };

            // Enforce non-overridable two-ledger hard feasibility.
            let Ok(snap) = worker.check_hard_feasibility(
                &ctx.constraints,
                ctx.estimator.as_ref(),
                ctx.now_unix_ms,
            ) else {
                continue;
            };

            // Enforce verified architecture.
            let Some(verified_arch) = verified.host_arch() else {
                continue;
            };
            if verified_arch != ctx.constraints.arch {
                continue;
            }
            if let Some(req_arch) = resolved.required_arch
                && verified_arch != req_arch
            {
                continue;
            }

            // Enforce sensitive NUMA isolation pool eligibility.
            if effective_sensitive
                && (!verified.catalog_entry.sensitive_pool_eligible
                    || !worker.profile.sensitive_numa_isolated)
            {
                continue;
            }

            // Enforce minimum normalized CPU performance score.
            if verified.cpu_perf_score.is_nan() || verified.cpu_perf_score < effective_min_perf {
                continue;
            }

            // Enforce required CPU ISA capabilities.
            if (verified.observed_cpu_caps_mask & effective_caps) != effective_caps {
                continue;
            }

            // Enforce GPU model and free GPU count.
            if effective_gpu_count > 0 || effective_gpu_kind.is_some() {
                if snap.gpu_free < effective_gpu_count {
                    continue;
                }
                if let Some(req_kind) = effective_gpu_kind
                    && verified.profile.gpu_kind.as_deref() != Some(req_kind)
                {
                    continue;
                }
            }

            let hourly_cost_millicents = verified.hourly_cost_millicents(ctx.constraints.tier);
            let (score, cpu_perf_score_milli) =
                compute_catalog_worker_score(verified.cpu_perf_score, hourly_cost_millicents);

            scored.push(CatalogScoredWorker {
                worker_id: wid,
                score,
                cpu_perf_score_milli,
                hourly_cost_millicents,
            });
        }

        // Strict deterministic ordering: highest score, highest perf, lowest cost, lowest worker_id.
        scored.sort_by_key(|c| {
            (
                Reverse(c.score),
                Reverse(c.cpu_perf_score_milli),
                c.hourly_cost_millicents,
                c.worker_id,
            )
        });
        scored
    }
}

impl Hook<BurstPlacementContext, Option<WorkerId>> for AmiCatalogFilterHook {
    fn id(&self) -> &str {
        &self.id
    }

    fn content_fingerprint(&self) -> &[u8] {
        &self.fingerprint
    }

    fn match_predicate(&self, ctx: &BurstPlacementContext) -> bool {
        !ctx.workers.is_empty()
    }

    fn evaluate(&self, ctx: &BurstPlacementContext) -> HookVerdict<Option<WorkerId>> {
        let scored = self.filter_and_score(ctx);
        match scored.first() {
            Some(best) => HookVerdict::Action(Some(best.worker_id)),
            None => HookVerdict::Action(None),
        }
    }
}

fn compute_hook_fingerprint(
    id: &str,
    priority: HookPriority,
    registry: &MachineRegistry,
    catalog: &WorkerCatalogSnapshot,
    req: &JobPlacementRequirements,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"rvisor-ami-catalog-filter-hook-v1\0");
    hasher.update((id.len() as u64).to_le_bytes());
    hasher.update(id.as_bytes());
    hasher.update((priority as i32).to_le_bytes());
    hasher.update(registry.registry_digest());
    hasher.update(catalog.content_fingerprint());
    hasher.update(
        req.min_cpu_perf_score
            .map_or(0u32, f32::to_bits)
            .to_le_bytes(),
    );
    hasher.update([u8::from(req.min_cpu_perf_score.is_some())]);
    if let Some(class) = &req.cpu_class {
        hasher.update([1u8]);
        hasher.update((class.len() as u64).to_le_bytes());
        hasher.update(class.as_bytes());
    } else {
        hasher.update([0u8]);
    }
    hasher.update([match req.required_arch {
        None => 0u8,
        Some(HostArch::Arm64) => 1u8,
        Some(HostArch::X86_64) => 2u8,
    }]);
    if let Some(gpu) = &req.required_gpu_kind {
        hasher.update([1u8]);
        hasher.update((gpu.len() as u64).to_le_bytes());
        hasher.update(gpu.as_bytes());
    } else {
        hasher.update([0u8]);
    }
    hasher.update(req.min_gpu_count.to_le_bytes());
    hasher.update(req.required_cpu_caps.to_le_bytes());
    hasher.update([u8::from(req.sensitive)]);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}
