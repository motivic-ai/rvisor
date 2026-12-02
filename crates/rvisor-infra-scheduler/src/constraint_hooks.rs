//! Built-in Netfilter placement policy hooks bridging [`HookChain`],
//! [`WorkerCapacityLedger`], and `rvisor-infra-ami` (`MachineRegistry`,
//! `VersionRolloutWindow`, `BinaryVersion`) for `#687` & `#794`.
//!
//! All hooks are pure, deterministic, allocation-free on the hot evaluation
//! path, and free of `unsafe` code (`#![forbid(unsafe_code)]`).

use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_infra_ami::{
    BinaryVersion, MachineCatalogEntry, MachineProfile, MachineRegistry, VersionRolloutWindow,
};
use rvisor_protocol::{GpuRequirement, GpuSlotClass, JobTier, WorkerId};
use sha2::{Digest, Sha256};

use crate::admission_policy::ami_str_to_host_arch;
use crate::bursting::{JobPlacementConstraints, WorkerCapacityLedger, WorkerLedgerSnapshot};
use crate::gpu_class::GpuClassRequirement;
use crate::hook_chain::{
    BuiltinPlacementFallback, BurstPlacementContext, DEFAULT_POKC_K, Hook, HookChain, HookVerdict,
    PlacementHardGuardrail,
};

/// Converts a floating-point normalized `cpu_perf_score` (for example `1.5`)
/// into fixed-point milli-units (`1_500`).
///
/// Non-finite or non-positive scores clamp to `0`.
#[inline]
pub fn perf_score_to_milli(score: f32) -> u32 {
    if !score.is_finite() || score <= 0.0 {
        return 0;
    }
    let scaled = (f64::from(score) * 1_000.0).round();
    if scaled >= f64::from(u32::MAX) {
        u32::MAX
    } else if scaled <= 0.0 {
        0
    } else {
        scaled as u32
    }
}

/// Per-worker placement metadata complementing [`crate::bursting::WorkerCapacityLedger`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerPlacementMeta {
    /// Monotonic `vN` binary version running on this worker.
    pub binary_version: BinaryVersion,
    /// Numeric region identifier matching `JobId::region_id()`.
    pub region_id: u16,
    /// Cloud instance type or bare-metal class name (for example `"c7a.metal"`, `"g6e.xlarge"`).
    pub machine_class: String,
    /// Normalized single-core CPU performance score in milli-units (`1.0` -> `1_000`).
    pub cpu_perf_score: u32,
    /// Optional attached GPU model identifier (for example `"nvidia-h100"`).
    pub gpu_kind: Option<String>,
    /// Available GPU count advertised by this worker metadata sidecar.
    pub gpu_free: u16,
    /// Optional detailed GPU slot classes advertised by the worker (`HostProbe::gpu_classes`).
    pub gpu_classes: Vec<GpuSlotClass>,
    /// Whether this worker belongs to the isolated NUMA/chiplet pool reserved for `sensitive` jobs.
    pub dedicated_sensitive_pool: bool,
    /// Guest-visible CPU ISA capability bitmask (matching [`rvisor_infra_ami::cpu_caps`]).
    pub cpu_caps_mask: u64,
}

impl WorkerPlacementMeta {
    /// Constructs [`WorkerPlacementMeta`] from a frozen [`MachineProfile`].
    pub fn from_machine_profile(
        profile: &MachineProfile,
        binary_version: BinaryVersion,
        region_id: u16,
        cpu_caps_mask: u64,
        dedicated_sensitive_pool: bool,
    ) -> Self {
        Self {
            binary_version,
            region_id,
            machine_class: profile.machine_type.clone(),
            cpu_perf_score: perf_score_to_milli(profile.cpu_perf_score),
            gpu_kind: profile.gpu_kind.clone(),
            gpu_free: profile.gpu_count,
            gpu_classes: Vec::new(),
            dedicated_sensitive_pool,
            cpu_caps_mask,
        }
    }

    /// Constructs [`WorkerPlacementMeta`] from a full [`MachineCatalogEntry`].
    ///
    /// `dedicated_sensitive_pool` is enabled only when both requested and
    /// permitted by `entry.sensitive_pool_eligible`.
    pub fn from_catalog_entry(
        entry: &MachineCatalogEntry,
        binary_version: BinaryVersion,
        region_id: u16,
        dedicated_sensitive_pool: bool,
    ) -> Self {
        Self::from_machine_profile(
            &entry.profile,
            binary_version,
            region_id,
            entry.cpu_caps_mask,
            dedicated_sensitive_pool && entry.sensitive_pool_eligible,
        )
    }

    /// Overrides the sidecar `gpu_free` count.
    #[inline]
    pub const fn with_gpu_free(mut self, gpu_free: u16) -> Self {
        self.gpu_free = gpu_free;
        self
    }

    /// Attaches worker-advertised [`GpuSlotClass`] inventory (`HostProbe::gpu_classes`).
    pub fn with_gpu_classes(mut self, gpu_classes: Vec<GpuSlotClass>) -> Self {
        self.gpu_classes = gpu_classes;
        self
    }

    /// Returns `true` when this worker advertises any GPU hardware.
    #[inline]
    pub fn has_gpu(&self) -> bool {
        self.gpu_kind.is_some() || self.gpu_free > 0 || !self.gpu_classes.is_empty()
    }
}

/// Immutable/shared sidecar index mapping [`WorkerId`] to [`WorkerPlacementMeta`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerHardwareIndex {
    workers: BTreeMap<WorkerId, WorkerPlacementMeta>,
}

impl WorkerHardwareIndex {
    /// Creates an empty hardware index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or updates metadata for `worker_id`.
    pub fn insert(
        &mut self,
        worker_id: WorkerId,
        meta: WorkerPlacementMeta,
    ) -> Option<WorkerPlacementMeta> {
        self.workers.insert(worker_id, meta)
    }

    /// Removes metadata for `worker_id`.
    pub fn remove(&mut self, worker_id: WorkerId) -> Option<WorkerPlacementMeta> {
        self.workers.remove(&worker_id)
    }

    /// Looks up metadata for `worker_id`.
    #[inline]
    pub fn get(&self, worker_id: WorkerId) -> Option<&WorkerPlacementMeta> {
        self.workers.get(&worker_id)
    }

    /// Number of indexed workers.
    #[inline]
    pub fn len(&self) -> usize {
        self.workers.len()
    }

    /// Returns `true` if no workers are indexed.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.workers.is_empty()
    }

    /// Iterates indexed workers in deterministic [`WorkerId`] order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (&WorkerId, &WorkerPlacementMeta)> {
        self.workers.iter()
    }

    /// Computes a deterministic SHA-256 fingerprint of all indexed worker metadata.
    pub fn content_fingerprint(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-worker-hardware-index-v1\0");
        hasher.update((self.workers.len() as u64).to_le_bytes());
        for (wid, meta) in &self.workers {
            hasher.update(wid.to_le_bytes());
            hasher.update(meta.binary_version.raw().to_le_bytes());
            hasher.update(meta.region_id.to_le_bytes());
            hash_len_prefixed(&mut hasher, meta.machine_class.as_bytes());
            hasher.update(meta.cpu_perf_score.to_le_bytes());
            match &meta.gpu_kind {
                Some(kind) => {
                    hasher.update([1u8]);
                    hash_len_prefixed(&mut hasher, kind.as_bytes());
                }
                None => hasher.update([0u8]),
            }
            hasher.update(meta.gpu_free.to_le_bytes());
            hasher.update([u8::from(meta.dedicated_sensitive_pool)]);
            hasher.update(meta.cpu_caps_mask.to_le_bytes());
        }
        hasher.finalize().into()
    }
}

impl FromIterator<(WorkerId, WorkerPlacementMeta)> for WorkerHardwareIndex {
    fn from_iter<T: IntoIterator<Item = (WorkerId, WorkerPlacementMeta)>>(iter: T) -> Self {
        Self {
            workers: iter.into_iter().collect(),
        }
    }
}

#[inline]
fn worker_matches_exact_gpu_class(
    constraints: &JobPlacementConstraints,
    worker: &WorkerCapacityLedger,
    meta: &WorkerPlacementMeta,
) -> bool {
    if constraints.gpu_count == 0 {
        return true;
    }
    let Some(exact) = constraints.gpu_exact_class.as_ref() else {
        return true;
    };
    GpuClassRequirement::exact(exact.clone(), constraints.gpu_count)
        .matches_inventory(worker.profile.gpu_total, &meta.gpu_classes)
}

#[inline]
fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Returns `true` if `cand` is a better candidate than `best` under the
/// tightest-fit (non-bursting) or PSI-headroom-spread (bursting) tie-breaker.
#[inline]
fn is_better_fit(
    cand: &WorkerLedgerSnapshot,
    best: &WorkerLedgerSnapshot,
    is_bursting: bool,
) -> bool {
    if !is_bursting {
        // Tightest-fit packing: smallest effective free RAM, then CPU, then WorkerId.
        (
            cand.effective_free_ram_mib,
            cand.effective_free_cpu_millis,
            cand.worker_id,
        ) < (
            best.effective_free_ram_mib,
            best.effective_free_cpu_millis,
            best.worker_id,
        )
    } else {
        // Spread bursting jobs across PSI-adjusted headroom; tie-break by smallest WorkerId.
        let cand_headroom = (
            cand.psi_adjusted_free_ram_mib(),
            cand.psi_adjusted_free_cpu_millis(),
        );
        let best_headroom = (
            best.psi_adjusted_free_ram_mib(),
            best.psi_adjusted_free_cpu_millis(),
        );
        cand_headroom > best_headroom
            || (cand_headroom == best_headroom && cand.worker_id < best.worker_id)
    }
}

// ---------------------------------------------------------------------------
// 1. SensitiveNumaPoolHook
// ---------------------------------------------------------------------------

/// Netfilter placement [`Hook`] enforcing strict NUMA/chiplet pool isolation
/// for `sensitive` workloads.
///
/// Matches whenever `ctx.constraints.sensitive` is `true`, selects the
/// tightest-fit hard-feasible worker with `dedicated_sensitive_pool == true`,
/// and hard-rejects (`HookVerdict::Action(None)`) rather than allowing a
/// sensitive workload to spill onto a shared bursting host.
pub struct SensitiveNumaPoolHook {
    id: String,
    index: Arc<WorkerHardwareIndex>,
    fingerprint: [u8; 32],
}

impl SensitiveNumaPoolHook {
    /// Creates a [`SensitiveNumaPoolHook`] with the default hook identifier.
    pub fn new(index: Arc<WorkerHardwareIndex>) -> Self {
        Self::with_id("sensitive_numa_pool_hook", index)
    }

    /// Creates a [`SensitiveNumaPoolHook`] with an explicit hook identifier.
    pub fn with_id(id: impl Into<String>, index: Arc<WorkerHardwareIndex>) -> Self {
        let id = id.into();
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-sensitive-numa-pool-hook-v1\0");
        hash_len_prefixed(&mut hasher, id.as_bytes());
        hasher.update(index.content_fingerprint());
        Self {
            id,
            index,
            fingerprint: hasher.finalize().into(),
        }
    }

    /// Underlying [`WorkerHardwareIndex`].
    #[inline]
    pub fn index(&self) -> &Arc<WorkerHardwareIndex> {
        &self.index
    }
}

impl Hook<BurstPlacementContext, Option<WorkerId>> for SensitiveNumaPoolHook {
    fn id(&self) -> &str {
        &self.id
    }

    fn content_fingerprint(&self) -> &[u8] {
        &self.fingerprint
    }

    fn match_predicate(&self, ctx: &BurstPlacementContext) -> bool {
        ctx.constraints.sensitive
    }

    fn evaluate(&self, ctx: &BurstPlacementContext) -> HookVerdict<Option<WorkerId>> {
        // Sensitive jobs must never burst.
        if ctx.constraints.is_bursting() {
            return HookVerdict::Action(None);
        }

        let mut best: Option<WorkerLedgerSnapshot> = None;
        for worker in &ctx.workers {
            let Some(meta) = self.index.get(worker.profile.worker_id) else {
                continue;
            };
            if !meta.dedicated_sensitive_pool {
                continue;
            }
            if !worker_matches_exact_gpu_class(&ctx.constraints, worker, meta) {
                continue;
            }
            let Ok(snap) = worker.check_hard_feasibility(
                &ctx.constraints,
                ctx.estimator.as_ref(),
                ctx.now_unix_ms,
            ) else {
                continue;
            };
            if best.is_none_or(|cur| is_better_fit(&snap, &cur, false)) {
                best = Some(snap);
            }
        }

        HookVerdict::Action(best.map(|s| s.worker_id))
    }
}

// ---------------------------------------------------------------------------
// 2. AmiRolloutVersionHook
// ---------------------------------------------------------------------------

/// Netfilter placement [`Hook`] steering jobs onto `target_version` workers
/// during rolling `N`/`N-1` binary upgrades while strictly refusing workers
/// outside [`VersionRolloutWindow`].
pub struct AmiRolloutVersionHook {
    id: String,
    window: VersionRolloutWindow,
    target_version: BinaryVersion,
    index: Arc<WorkerHardwareIndex>,
    fingerprint: [u8; 32],
}

impl AmiRolloutVersionHook {
    /// Creates an [`AmiRolloutVersionHook`] targeting `target_version` within `window`.
    pub fn new(
        window: VersionRolloutWindow,
        target_version: BinaryVersion,
        index: Arc<WorkerHardwareIndex>,
    ) -> Self {
        Self::with_id("ami_rollout_version_hook", window, target_version, index)
    }

    /// Creates an [`AmiRolloutVersionHook`] targeting `window.current()`.
    pub fn for_window(window: VersionRolloutWindow, index: Arc<WorkerHardwareIndex>) -> Self {
        Self::new(window, window.current(), index)
    }

    /// Creates an [`AmiRolloutVersionHook`] with an explicit hook identifier.
    pub fn with_id(
        id: impl Into<String>,
        window: VersionRolloutWindow,
        target_version: BinaryVersion,
        index: Arc<WorkerHardwareIndex>,
    ) -> Self {
        let id = id.into();
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-ami-rollout-version-hook-v1\0");
        hash_len_prefixed(&mut hasher, id.as_bytes());
        hasher.update(window.min_supported().raw().to_le_bytes());
        hasher.update(window.current().raw().to_le_bytes());
        hasher.update(target_version.raw().to_le_bytes());
        hasher.update(index.content_fingerprint());
        Self {
            id,
            window,
            target_version,
            index,
            fingerprint: hasher.finalize().into(),
        }
    }

    /// Active rollout compatibility window.
    #[inline]
    pub const fn window(&self) -> VersionRolloutWindow {
        self.window
    }

    /// Preferred target binary version within [`Self::window`].
    #[inline]
    pub const fn target_version(&self) -> BinaryVersion {
        self.target_version
    }
}

impl Hook<BurstPlacementContext, Option<WorkerId>> for AmiRolloutVersionHook {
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
        let is_bursting = ctx.constraints.is_bursting();
        let mut any_in_window_feasible = false;
        let mut best_target: Option<WorkerLedgerSnapshot> = None;

        for worker in &ctx.workers {
            let Some(meta) = self.index.get(worker.profile.worker_id) else {
                continue;
            };
            if !self.window.is_supported(meta.binary_version) {
                continue;
            }
            if !worker_matches_exact_gpu_class(&ctx.constraints, worker, meta) {
                continue;
            }
            let Ok(snap) = worker.check_hard_feasibility(
                &ctx.constraints,
                ctx.estimator.as_ref(),
                ctx.now_unix_ms,
            ) else {
                continue;
            };
            any_in_window_feasible = true;
            if meta.binary_version == self.target_version
                && best_target.is_none_or(|cur| is_better_fit(&snap, &cur, is_bursting))
            {
                best_target = Some(snap);
            }
        }

        if let Some(best) = best_target {
            HookVerdict::Action(Some(best.worker_id))
        } else if !any_in_window_feasible {
            // Refuse placement rather than landing on out-of-window hosts.
            HookVerdict::Action(None)
        } else {
            // Valid in-window (e.g. vN-1) workers exist; let downstream hooks or fallback decide.
            HookVerdict::Continue
        }
    }
}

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
                            snap.effective_free_ram_mib,
                            snap.effective_free_cpu_millis,
                            snap.worker_id,
                        ) < (
                            best_gpu_free,
                            best_snap.effective_free_ram_mib,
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
            if !worker_matches_exact_gpu_class(&ctx.constraints, worker, meta) {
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

        // Key: (cpu_perf_score, hourly_cost, effective_free_ram_mib, effective_free_cpu_millis, worker_id)
        // Minimizing this tuple picks the tightest-fit performance tier, then lowest hourly cost,
        // then tightest resource fit, then deterministic lowest WorkerId.
        let mut best: Option<(u32, u64, u64, u32, WorkerId)> = None;

        for worker in &ctx.workers {
            let Some(meta) = self.index.get(worker.profile.worker_id) else {
                continue;
            };
            if meta.cpu_perf_score < effective_min_perf_milli {
                continue;
            }
            if (meta.cpu_caps_mask & effective_caps) != effective_caps {
                continue;
            }
            if !worker_matches_exact_gpu_class(&ctx.constraints, worker, meta) {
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
                meta.cpu_perf_score,
                hourly_cost,
                snap.effective_free_ram_mib,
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

// ---------------------------------------------------------------------------
// Production placement chain builder
// ---------------------------------------------------------------------------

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
