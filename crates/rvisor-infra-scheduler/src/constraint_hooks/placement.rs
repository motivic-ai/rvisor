use std::sync::Arc;

use rvisor_infra_ami::MachineRegistry;
use rvisor_protocol::{GpuRequirement, JobTier, WorkerId};
use sha2::{Digest, Sha256};

use crate::admission_policy::ami_str_to_host_arch;
use crate::bursting::WorkerLedgerSnapshot;
use crate::gpu_class::GpuClassRequirement;
use crate::hook_chain::{BurstPlacementContext, Hook, HookVerdict};

use super::index::{
    WorkerHardwareIndex, WorkerPlacementMeta, hash_len_prefixed, is_better_fit,
    perf_score_to_milli, worker_matches_exact_gpu_class,
};

// ---------------------------------------------------------------------------
// 3. GpuAffinityScarcityHook
// ---------------------------------------------------------------------------

/// Netfilter placement [`Hook`] that packs GPU jobs onto tightest-fit matching
/// GPU workers and steers CPU-only jobs away from scarce GPU workers.
pub struct GpuAffinityScarcityHook {
    id: String,
    index: Arc<WorkerHardwareIndex>,
    strict_gpu_isolation: bool,
    fingerprint: [u8; 32],
}

impl GpuAffinityScarcityHook {
    /// Creates a [`GpuAffinityScarcityHook`] with the default hook identifier.
    pub fn new(index: Arc<WorkerHardwareIndex>, strict_gpu_isolation: bool) -> Self {
        Self::with_id("gpu_affinity_scarcity_hook", index, strict_gpu_isolation)
    }

    /// Creates a [`GpuAffinityScarcityHook`] with an explicit hook identifier.
    pub fn with_id(
        id: impl Into<String>,
        index: Arc<WorkerHardwareIndex>,
        strict_gpu_isolation: bool,
    ) -> Self {
        let id = id.into();
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-gpu-affinity-scarcity-hook-v1\0");
        hash_len_prefixed(&mut hasher, id.as_bytes());
        hasher.update([u8::from(strict_gpu_isolation)]);
        hasher.update(index.content_fingerprint());
        Self {
            id,
            index,
            strict_gpu_isolation,
            fingerprint: hasher.finalize().into(),
        }
    }

    /// Whether CPU-only jobs are hard-rejected when only GPU workers have capacity.
    #[inline]
    pub const fn strict_gpu_isolation(&self) -> bool {
        self.strict_gpu_isolation
    }
}

impl Hook<BurstPlacementContext, Option<WorkerId>> for GpuAffinityScarcityHook {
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
        let required_gpus = ctx.constraints.gpu_count;
        if required_gpus > 0 {
            let (gpu_class_req, fallback_kind) = match ctx.constraints.gpu_exact_class.as_ref() {
                Some(exact) => (
                    GpuClassRequirement::exact(exact.clone(), required_gpus),
                    None,
                ),
                None => {
                    let Some(required_kind) = ctx.constraints.gpu_kind.as_deref() else {
                        return HookVerdict::Action(None);
                    };
                    (
                        GpuClassRequirement::from_gpu_requirement(&GpuRequirement {
                            kind: required_kind.to_owned(),
                            count: required_gpus,
                        }),
                        Some(required_kind),
                    )
                }
            };
            let mut best: Option<(u16, WorkerLedgerSnapshot)> = None;
            for worker in &ctx.workers {
                let meta = self.index.get(worker.profile.worker_id);
                let classes = meta.map_or(&[][..], |m| m.gpu_classes.as_slice());
                if fallback_kind.is_none() || !classes.is_empty() {
                    if !gpu_class_req.matches_inventory(worker.profile.gpu_total, classes) {
                        continue;
                    }
                } else {
                    let worker_gpu_kind = meta
                        .and_then(|m| m.gpu_kind.as_deref())
                        .or(worker.profile.gpu_kind.as_deref());
                    if worker_gpu_kind != fallback_kind {
                        continue;
                    }
                }
                let Ok(snap) = worker.check_hard_feasibility(
                    &ctx.constraints,
                    ctx.estimator.as_ref(),
                    ctx.now_unix_ms,
                ) else {
                    continue;
                };
                let effective_gpu_free =
                    meta.map_or(snap.gpu_free, |m| snap.gpu_free.min(m.gpu_free));
                if effective_gpu_free < required_gpus {
                    continue;
                }
                let replace = match best {
                    None => true,
                    Some((best_gpu_free, best_snap)) => {
                        (
                            effective_gpu_free,
                            snap.effective_free_memory_mib,
                            snap.effective_free_cpu_millis,
                            snap.worker_id,
                        ) < (
                            best_gpu_free,
                            best_snap.effective_free_memory_mib,
                            best_snap.effective_free_cpu_millis,
                            best_snap.worker_id,
                        )
                    }
                };
                if replace {
                    best = Some((effective_gpu_free, snap));
                }
            }
            return HookVerdict::Action(best.map(|(_, s)| s.worker_id));
        }

        // CPU-only job: prefer non-GPU hard-feasible workers to protect scarce GPU hosts.
        let is_bursting = ctx.constraints.is_bursting();
        let mut best_non_gpu: Option<WorkerLedgerSnapshot> = None;
        for worker in &ctx.workers {
            let meta = self.index.get(worker.profile.worker_id);
            let is_gpu_host = worker.profile.gpu_total > 0
                || worker.profile.gpu_kind.is_some()
                || meta.is_some_and(WorkerPlacementMeta::has_gpu);
            if is_gpu_host {
                continue;
            }
            let Ok(snap) = worker.check_hard_feasibility(
                &ctx.constraints,
                ctx.estimator.as_ref(),
                ctx.now_unix_ms,
            ) else {
                continue;
            };
            if best_non_gpu.is_none_or(|cur| is_better_fit(&snap, &cur, is_bursting)) {
                best_non_gpu = Some(snap);
            }
        }

        if let Some(best) = best_non_gpu {
            HookVerdict::Action(Some(best.worker_id))
        } else if self.strict_gpu_isolation {
            HookVerdict::Action(None)
        } else {
            HookVerdict::Continue
        }
    }
}

// ---------------------------------------------------------------------------
// 4. RegionLocalityHook
// ---------------------------------------------------------------------------

/// Netfilter placement [`Hook`] honoring the 6-bit region ID encoded in
/// [`rvisor_protocol::JobId::region_id`].
///
/// When `job_id.region_id() != 0`, selects the best hard-feasible worker whose
/// `WorkerPlacementMeta::region_id` matches. When none match, hard-rejects if
/// `strict_region` is `true`, otherwise returns `HookVerdict::Continue` for
/// cross-region spillover.
pub struct RegionLocalityHook {
    id: String,
    index: Arc<WorkerHardwareIndex>,
    strict_region: bool,
    fingerprint: [u8; 32],
}

impl RegionLocalityHook {
    /// Creates a [`RegionLocalityHook`] with the default hook identifier.
    pub fn new(index: Arc<WorkerHardwareIndex>, strict_region: bool) -> Self {
        Self::with_id("region_locality_hook", index, strict_region)
    }

    /// Creates a [`RegionLocalityHook`] with an explicit hook identifier.
    pub fn with_id(
        id: impl Into<String>,
        index: Arc<WorkerHardwareIndex>,
        strict_region: bool,
    ) -> Self {
        let id = id.into();
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-region-locality-hook-v1\0");
        hash_len_prefixed(&mut hasher, id.as_bytes());
        hasher.update([u8::from(strict_region)]);
        hasher.update(index.content_fingerprint());
        Self {
            id,
            index,
            strict_region,
            fingerprint: hasher.finalize().into(),
        }
    }

    /// Whether cross-region spillover is forbidden when no local worker is feasible.
    #[inline]
    pub const fn strict_region(&self) -> bool {
        self.strict_region
    }
}

impl Hook<BurstPlacementContext, Option<WorkerId>> for RegionLocalityHook {
    fn id(&self) -> &str {
        &self.id
    }

    fn content_fingerprint(&self) -> &[u8] {
        &self.fingerprint
    }

    fn match_predicate(&self, ctx: &BurstPlacementContext) -> bool {
        ctx.job_id.region_id() != 0
    }

    fn evaluate(&self, ctx: &BurstPlacementContext) -> HookVerdict<Option<WorkerId>> {
        let target_region = u16::from(ctx.job_id.region_id());
        let is_bursting = ctx.constraints.is_bursting();
        let mut best: Option<WorkerLedgerSnapshot> = None;

        for worker in &ctx.workers {
            let Some(meta) = self.index.get(worker.profile.worker_id) else {
                continue;
            };
            if meta.region_id != target_region {
                continue;
            }
            if !worker_matches_exact_gpu_class(&ctx.constraints, meta) {
                continue;
            }
            let Ok(snap) = worker.check_hard_feasibility(
                &ctx.constraints,
                ctx.estimator.as_ref(),
                ctx.now_unix_ms,
            ) else {
                continue;
            };
            if best.is_none_or(|cur| is_better_fit(&snap, &cur, is_bursting)) {
                best = Some(snap);
            }
        }

        if let Some(snap) = best {
            HookVerdict::Action(Some(snap.worker_id))
        } else if self.strict_region {
            HookVerdict::Action(None)
        } else {
            HookVerdict::Continue
        }
    }
}

// ---------------------------------------------------------------------------
// 5. MachinePerfTierHook
// ---------------------------------------------------------------------------

/// Netfilter placement [`Hook`] enforcing minimum CPU performance score and
/// CPU ISA capability bitmasks resolved via [`MachineRegistry`], routing jobs
/// to the lowest-cost / tightest-fit hardware tier that satisfies the floor.
pub struct MachinePerfTierHook {
    id: String,
    registry: Arc<MachineRegistry>,
    index: Arc<WorkerHardwareIndex>,
    cpu_class: Option<String>,
    min_cpu_perf_milli: u32,
    required_cpu_caps_mask: u64,
    fingerprint: [u8; 32],
}

impl MachinePerfTierHook {
    /// Creates a [`MachinePerfTierHook`] backed by `registry` and `index`.
    pub fn new(registry: Arc<MachineRegistry>, index: Arc<WorkerHardwareIndex>) -> Self {
        Self::with_id("machine_perf_tier_hook", registry, index)
    }

    /// Creates a [`MachinePerfTierHook`] with an explicit hook identifier.
    pub fn with_id(
        id: impl Into<String>,
        registry: Arc<MachineRegistry>,
        index: Arc<WorkerHardwareIndex>,
    ) -> Self {
        let id = id.into();
        let mut hook = Self {
            id,
            registry,
            index,
            cpu_class: None,
            min_cpu_perf_milli: 0,
            required_cpu_caps_mask: 0,
            fingerprint: [0u8; 32],
        };
        hook.recompute_fingerprint();
        hook
    }

    /// Requires a symbolic `cpu_class` alias resolved via [`MachineRegistry::resolve_cpu_class`].
    pub fn with_cpu_class(mut self, cpu_class: impl Into<String>) -> Self {
        self.cpu_class = Some(cpu_class.into());
        self.recompute_fingerprint();
        self
    }

    /// Requires a minimum `cpu_perf_score` floor in milli-units (`1.2` -> `1_200`).
    pub fn with_min_cpu_perf_milli(mut self, min_cpu_perf_milli: u32) -> Self {
        self.min_cpu_perf_milli = min_cpu_perf_milli;
        self.recompute_fingerprint();
        self
    }

    /// Requires every bit in `required_cpu_caps_mask` to be present on the selected worker.
    pub fn with_required_cpu_caps_mask(mut self, required_cpu_caps_mask: u64) -> Self {
        self.required_cpu_caps_mask |= required_cpu_caps_mask;
        self.recompute_fingerprint();
        self
    }

    fn recompute_fingerprint(&mut self) {
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-machine-perf-tier-hook-v1\0");
        hash_len_prefixed(&mut hasher, self.id.as_bytes());
        hasher.update(self.registry.registry_digest());
        hasher.update(self.index.content_fingerprint());
        match &self.cpu_class {
            Some(cls) => {
                hasher.update([1u8]);
                hash_len_prefixed(&mut hasher, cls.as_bytes());
            }
            None => hasher.update([0u8]),
        }
        hasher.update(self.min_cpu_perf_milli.to_le_bytes());
        hasher.update(self.required_cpu_caps_mask.to_le_bytes());
        self.fingerprint = hasher.finalize().into();
    }

    #[inline]
    fn hourly_cost_millicents(&self, machine_class: &str, tier: JobTier) -> u64 {
        let Some(entry) = self.registry.get(machine_class) else {
            return u64::MAX;
        };
        match tier {
            JobTier::OnDemand => entry.hourly_on_demand_millicents,
            JobTier::Spot | JobTier::Batch => {
                if entry.hourly_spot_millicents > 0 {
                    entry.hourly_spot_millicents
                } else {
                    entry.hourly_on_demand_millicents
                }
            }
        }
    }
}

impl Hook<BurstPlacementContext, Option<WorkerId>> for MachinePerfTierHook {
    fn id(&self) -> &str {
        &self.id
    }

    fn content_fingerprint(&self) -> &[u8] {
        &self.fingerprint
    }

    fn match_predicate(&self, ctx: &BurstPlacementContext) -> bool {
        self.cpu_class.is_some()
            || self.min_cpu_perf_milli > 0
            || self.required_cpu_caps_mask != 0
            || ctx.constraints.min_cpu_perf_score > 0.0
            || ctx.constraints.cpu_caps != 0
    }

    fn evaluate(&self, ctx: &BurstPlacementContext) -> HookVerdict<Option<WorkerId>> {
        let mut effective_min_perf_milli = self
            .min_cpu_perf_milli
            .max(perf_score_to_milli(ctx.constraints.min_cpu_perf_score));
        let mut effective_caps = self.required_cpu_caps_mask | ctx.constraints.cpu_caps;

        if let Some(class_name) = &self.cpu_class {
            let Some(class_req) = self.registry.resolve_cpu_class(class_name) else {
                return HookVerdict::Action(None);
            };
            if let Some(arch_str) = class_req.arch.as_deref() {
                let Some(class_arch) = ami_str_to_host_arch(arch_str) else {
                    return HookVerdict::Action(None);
                };
                if class_arch != ctx.constraints.arch {
                    return HookVerdict::Action(None);
                }
            }
            effective_min_perf_milli =
                effective_min_perf_milli.max(perf_score_to_milli(class_req.min_cpu_perf_score));
            effective_caps |= class_req.required_cpu_caps_mask;
        }

        // Key: (cpu_perf_score, hourly_cost, effective_free_memory_mib, effective_free_cpu_millis, worker_id)
        // Minimizing this tuple picks the tightest-fit performance tier, then lowest hourly cost,
        // then tightest resource fit, then deterministic lowest WorkerId.
        let mut best: Option<(u32, u64, u64, u32, WorkerId)> = None;

        for worker in &ctx.workers {
            let Some(meta) = self.index.get(worker.profile.worker_id) else {
                continue;
            };
            if meta.cpu_perf_score_milli < effective_min_perf_milli {
                continue;
            }
            if (meta.cpu_caps_mask & effective_caps) != effective_caps {
                continue;
            }
            if !worker_matches_exact_gpu_class(&ctx.constraints, meta) {
                continue;
            }
            let Ok(snap) = worker.check_hard_feasibility(
                &ctx.constraints,
                ctx.estimator.as_ref(),
                ctx.now_unix_ms,
            ) else {
                continue;
            };
            let hourly_cost =
                self.hourly_cost_millicents(&meta.machine_class, ctx.constraints.tier);
            let key = (
                meta.cpu_perf_score_milli,
                hourly_cost,
                snap.effective_free_memory_mib,
                snap.effective_free_cpu_millis,
                snap.worker_id,
            );
            if best.is_none_or(|cur| key < cur) {
                best = Some(key);
            }
        }

        HookVerdict::Action(best.map(|(_, _, _, _, wid)| wid))
    }
}
