use std::sync::Arc;

use rvisor_infra_ami::{BinaryVersion, VersionRolloutWindow};
use rvisor_protocol::WorkerId;
use sha2::{Digest, Sha256};

use crate::bursting::WorkerLedgerSnapshot;
use crate::hook_chain::{BurstPlacementContext, Hook, HookVerdict};

use super::index::{
    WorkerHardwareIndex, hash_len_prefixed, is_better_fit, worker_matches_exact_gpu_class,
};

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
