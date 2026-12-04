use std::collections::BTreeMap;
use std::fmt;

use rvisor_infra_ami::MachineRegistry;
use rvisor_protocol::{HostArch, WorkerId};
use sha2::{Digest, Sha256};

use super::join::{VerifiedWorkerProfile, ami_str_to_host_arch};

/// Immutable-friendly snapshot mapping admitted [`WorkerId`]s to their
/// [`VerifiedWorkerProfile`]s for lock-free evaluation inside placement hooks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkerCatalogSnapshot {
    workers: BTreeMap<WorkerId, VerifiedWorkerProfile>,
}

impl WorkerCatalogSnapshot {
    /// Creates an empty catalog snapshot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or updates a verified worker profile.
    pub fn insert(
        &mut self,
        worker_id: WorkerId,
        profile: VerifiedWorkerProfile,
    ) -> Option<VerifiedWorkerProfile> {
        self.workers.insert(worker_id, profile)
    }

    /// Removes a worker from the snapshot.
    pub fn remove(&mut self, worker_id: WorkerId) -> Option<VerifiedWorkerProfile> {
        self.workers.remove(&worker_id)
    }

    /// Looks up a verified worker profile by [`WorkerId`].
    #[inline]
    pub fn get(&self, worker_id: WorkerId) -> Option<&VerifiedWorkerProfile> {
        self.workers.get(&worker_id)
    }

    /// Number of verified workers in this snapshot.
    #[inline]
    pub fn len(&self) -> usize {
        self.workers.len()
    }

    /// Returns `true` when no workers are registered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.workers.is_empty()
    }

    /// Iterates verified workers in deterministic [`WorkerId`] order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (&WorkerId, &VerifiedWorkerProfile)> {
        self.workers.iter()
    }

    /// Deterministic SHA-256 fingerprint of this catalog snapshot.
    pub fn content_fingerprint(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"rvisor-worker-catalog-snapshot-v1\0");
        hasher.update((self.workers.len() as u64).to_le_bytes());
        for (wid, prof) in &self.workers {
            hasher.update(wid.to_le_bytes());
            let mt = prof.profile.machine_type.as_bytes();
            hasher.update((mt.len() as u64).to_le_bytes());
            hasher.update(mt);
            hasher.update(prof.binary_version.raw().to_le_bytes());
            hasher.update(prof.observed_cpu_caps_mask.to_le_bytes());
            hasher.update(prof.registry_digest);
        }
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }
}

impl FromIterator<(WorkerId, VerifiedWorkerProfile)> for WorkerCatalogSnapshot {
    fn from_iter<T: IntoIterator<Item = (WorkerId, VerifiedWorkerProfile)>>(iter: T) -> Self {
        Self {
            workers: iter.into_iter().collect(),
        }
    }
}

/// Optional catalog-level placement requirements evaluated by [`super::AmiCatalogFilterHook`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobPlacementRequirements {
    /// Minimum normalized `cpu_perf_score` (combined with any resolved `cpu_class`).
    pub min_cpu_perf_score: Option<f32>,
    /// Symbolic CPU class alias resolved via [`MachineRegistry::resolve_cpu_class`]
    /// (for example `"zen5"`, `"graviton4"`, `"sapphire-rapids"`).
    pub cpu_class: Option<String>,
    /// Optional required architecture.
    pub required_arch: Option<HostArch>,
    /// Optional required GPU model identifier (for example `"nvidia-h100"`).
    pub required_gpu_kind: Option<String>,
    /// Minimum required free GPU count (`0` means no GPU count floor).
    pub min_gpu_count: u16,
    /// Required CPU ISA capability bitmask (every set bit must be present).
    pub required_cpu_caps: u64,
    /// When `true`, enforces non-bursting `sensitive` NUMA pool isolation.
    pub sensitive: bool,
}

impl JobPlacementRequirements {
    /// Creates empty placement requirements (matches any verified catalog worker).
    pub fn new() -> Self {
        Self::default()
    }

    /// Requires a symbolic `cpu_class` alias (for example `"zen5"`).
    pub fn with_cpu_class(mut self, cpu_class: impl Into<String>) -> Self {
        self.cpu_class = Some(cpu_class.into());
        self
    }

    /// Requires `cpu_perf_score >= min_score`.
    pub const fn with_min_cpu_perf_score(mut self, min_score: f32) -> Self {
        self.min_cpu_perf_score = Some(min_score);
        self
    }

    /// Requires a specific [`HostArch`].
    pub const fn with_arch(mut self, arch: HostArch) -> Self {
        self.required_arch = Some(arch);
        self
    }

    /// Requires a specific GPU model and minimum count.
    pub fn with_gpu(mut self, kind: impl Into<String>, min_count: u16) -> Self {
        self.required_gpu_kind = Some(kind.into());
        self.min_gpu_count = min_count;
        self
    }

    /// Requires all bits in `caps` to be present in the worker's `cpu_caps_mask`.
    pub const fn with_cpu_caps(mut self, caps: u64) -> Self {
        self.required_cpu_caps |= caps;
        self
    }

    /// Enables non-bursting `sensitive` NUMA pool isolation.
    pub const fn with_sensitive(mut self, sensitive: bool) -> Self {
        self.sensitive = sensitive;
        self
    }

    /// Resolves `cpu_class` against `registry` and validates architecture consistency.
    pub fn resolve(
        &self,
        registry: &MachineRegistry,
    ) -> Result<ResolvedPlacementRequirements, RequirementsResolveError> {
        let class_req = match &self.cpu_class {
            Some(name) => Some(
                registry
                    .resolve_cpu_class(name)
                    .ok_or_else(|| RequirementsResolveError::UnknownCpuClass(name.clone()))?,
            ),
            None => None,
        };

        let class_arch =
            match class_req.as_ref().and_then(|r| r.arch.as_deref()) {
                Some(arch_str) => Some(ami_str_to_host_arch(arch_str).ok_or_else(|| {
                    RequirementsResolveError::UnsupportedArch(arch_str.to_owned())
                })?),
                None => None,
            };

        let required_arch = match (self.required_arch, class_arch) {
            (Some(explicit), Some(from_class)) if explicit != from_class => {
                return Err(RequirementsResolveError::ConflictingArch {
                    explicit,
                    from_cpu_class: from_class,
                });
            }
            (Some(a), _) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };

        let min_cpu_perf_score = match (
            self.min_cpu_perf_score,
            class_req.as_ref().map(|r| r.min_cpu_perf_score),
        ) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => 0.0,
        };

        let required_cpu_caps =
            self.required_cpu_caps | class_req.as_ref().map_or(0, |r| r.required_cpu_caps_mask);

        Ok(ResolvedPlacementRequirements {
            min_cpu_perf_score,
            required_arch,
            required_gpu_kind: self.required_gpu_kind.clone(),
            min_gpu_count: self.min_gpu_count,
            required_cpu_caps,
            sensitive: self.sensitive,
        })
    }
}

/// Resolved, ready-to-evaluate catalog placement requirements.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedPlacementRequirements {
    pub min_cpu_perf_score: f32,
    pub required_arch: Option<HostArch>,
    pub required_gpu_kind: Option<String>,
    pub min_gpu_count: u16,
    pub required_cpu_caps: u64,
    pub sensitive: bool,
}

/// Error returned when resolving [`JobPlacementRequirements`] against a [`MachineRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequirementsResolveError {
    /// Symbolic `cpu_class` alias is unknown to the registry.
    UnknownCpuClass(String),
    /// Resolved class architecture is not a supported [`HostArch`].
    UnsupportedArch(String),
    /// Explicit `required_arch` conflicts with the architecture implied by `cpu_class`.
    ConflictingArch {
        explicit: HostArch,
        from_cpu_class: HostArch,
    },
}

impl fmt::Display for RequirementsResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCpuClass(name) => write!(f, "unknown cpu_class '{name}'"),
            Self::UnsupportedArch(arch) => write!(f, "unsupported architecture '{arch}'"),
            Self::ConflictingArch {
                explicit,
                from_cpu_class,
            } => write!(
                f,
                "required_arch {explicit:?} conflicts with cpu_class arch {from_cpu_class:?}"
            ),
        }
    }
}

impl std::error::Error for RequirementsResolveError {}
