use std::collections::BTreeMap;

use rvisor_infra_ami::{BinaryVersion, MachineCatalogEntry, MachineProfile};
use rvisor_protocol::{GpuSlotClass, WorkerId};
use sha2::{Digest, Sha256};

use crate::bursting::{JobPlacementConstraints, WorkerLedgerSnapshot};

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
    pub cpu_perf_score_milli: u32,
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
            cpu_perf_score_milli: perf_score_to_milli(profile.cpu_perf_score),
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
            hasher.update(meta.cpu_perf_score_milli.to_le_bytes());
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
pub(super) fn worker_matches_exact_gpu_class(
    constraints: &JobPlacementConstraints,
    meta: &WorkerPlacementMeta,
) -> bool {
    if constraints.gpu_count == 0 {
        return true;
    }
    let Some(exact) = constraints.gpu_exact_class.as_ref() else {
        return true;
    };
    meta.gpu_classes
        .iter()
        .any(|slot| slot.count >= constraints.gpu_count && slot.class == *exact)
}

#[inline]
pub(super) fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Returns `true` if `cand` is a better candidate than `best` under the
/// tightest-fit (non-bursting) or PSI-headroom-spread (bursting) tie-breaker.
#[inline]
pub(super) fn is_better_fit(
    cand: &WorkerLedgerSnapshot,
    best: &WorkerLedgerSnapshot,
    is_bursting: bool,
) -> bool {
    if !is_bursting {
        // Tightest-fit packing: smallest effective free RAM, then CPU, then WorkerId.
        (
            cand.effective_free_memory_mib,
            cand.effective_free_cpu_millis,
            cand.worker_id,
        ) < (
            best.effective_free_memory_mib,
            best.effective_free_cpu_millis,
            best.worker_id,
        )
    } else {
        // Spread bursting jobs across PSI-adjusted headroom; tie-break by smallest WorkerId.
        let cand_headroom = (
            cand.psi_adjusted_free_memory_mib(),
            cand.psi_adjusted_free_cpu_millis(),
        );
        let best_headroom = (
            best.psi_adjusted_free_memory_mib(),
            best.psi_adjusted_free_cpu_millis(),
        );
        cand_headroom > best_headroom
            || (cand_headroom == best_headroom && cand.worker_id < best.worker_id)
    }
}
