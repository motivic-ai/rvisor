//! Worker `Hello` admission verification and AMI catalog placement hook.
//!
//! Wires [`rvisor_infra_svid`] SPIFFE identity verification and
//! [`rvisor_infra_ami`] offline frozen [`MachineRegistry`] verification into
//! `rvisor-infra-scheduler` alongside [`crate::hook_chain::HookChain`]:
//!
//! 1. [`WorkerJoinAdmissionPolicy`] verifies a joining worker's SPIFFE SVID
//!    (`WorkloadRole::Worker`, expected trust domain and region), `N`/`N-1`
//!    monotonic [`BinaryVersion`] rollout window, and fast sysfs/CPUID/PCI
//!    [`HostHardwareFacts`] against the frozen [`MachineRegistry`] in
//!    sub-microsecond time (zero boot-time benchmarking).
//! 2. [`AmiCatalogFilterHook`] plugs into [`crate::hook_chain::HookChain`] as a
//!    native [`Hook`] over [`BurstPlacementContext`], filtering candidate
//!    workers against verified catalog metadata (including symbolic
//!    `cpu_class` resolution via [`MachineRegistry::resolve_cpu_class`], arch,
//!    GPU model/count, CPU capability bitmask, and non-bursting `sensitive`
//!    pool isolation) and scoring surviving workers with deterministic integer
//!    math combining normalized `cpu_perf_score` and cost-efficiency.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, BinaryVersion, HelloVerifyError, HostHardwareFacts,
    MachineCatalogEntry, MachineProfile, MachineRegistry, VerifyTolerances, VersionRolloutWindow,
    VersionSkewError,
};
use rvisor_infra_svid::{SvidError, SvidId, SvidRole, SvidRoleKind};
use rvisor_protocol::{HostArch, JobTier, WorkerId};
use sha2::{Digest, Sha256};

use crate::bursting::WorkerHardwareProfile;
use crate::hook_chain::{BurstPlacementContext, Hook, HookVerdict};

/// Converts a protocol [`HostArch`] into the canonical `rvisor-infra-ami`
/// architecture string (`"x86_64"` or `"aarch64"`).
#[inline]
pub const fn host_arch_to_ami_str(arch: HostArch) -> &'static str {
    match arch {
        HostArch::X86_64 => ARCH_X86_64,
        HostArch::Arm64 => ARCH_AARCH64,
    }
}

/// Converts a canonical `rvisor-infra-ami` architecture string into [`HostArch`].
#[inline]
pub fn ami_str_to_host_arch(arch: &str) -> Option<HostArch> {
    match arch {
        ARCH_X86_64 => Some(HostArch::X86_64),
        ARCH_AARCH64 => Some(HostArch::Arm64),
        _ => None,
    }
}

/// Structured error returned by [`WorkerJoinAdmissionPolicy::verify_worker_join`]
/// and [`WorkerJoinAdmissionPolicy::advance_rollout_window`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JoinAdmissionError {
    /// Peer SVID belongs to a different SPIFFE trust domain.
    TrustDomainMismatch { expected: String, actual: String },
    /// Peer SVID workload path could not be parsed as a canonical rvisor role.
    InvalidSvidRole(SvidError),
    /// Peer SVID has a non-worker workload role (for example `Edge`, `Api`, `Scheduler`, `Switch`).
    UnauthorizedRole { actual: SvidRoleKind },
    /// Peer SVID belongs to a different scheduling region.
    RegionMismatch { expected: String, actual: String },
    /// Worker binary version falls outside the active `N`/`N-1` rollout window.
    UnsupportedBinaryVersion(VersionSkewError),
    /// Binary version declared on the join envelope disagrees with `HostHardwareFacts::binary_version`.
    BinaryVersionMismatch {
        declared: BinaryVersion,
        hello: BinaryVersion,
    },
    /// Attempted to advance the rollout window backwards or to an invalid version.
    RolloutWindowRegression {
        current: BinaryVersion,
        attempted: BinaryVersion,
    },
    /// Fast sysfs/CPUID/PCI `Hello` facts failed frozen [`MachineRegistry`] verification.
    HardwareVerificationFailed(HelloVerifyError),
}

impl fmt::Display for JoinAdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TrustDomainMismatch { expected, actual } => {
                write!(
                    f,
                    "worker SVID trust domain mismatch: expected '{expected}', got '{actual}'"
                )
            }
            Self::InvalidSvidRole(err) => write!(f, "invalid worker SVID role: {err}"),
            Self::UnauthorizedRole { actual } => {
                write!(
                    f,
                    "unauthorized peer SVID role: expected Worker, got {actual:?}"
                )
            }
            Self::RegionMismatch { expected, actual } => {
                write!(
                    f,
                    "cross-region worker join rejected: expected region '{expected}', got '{actual}'"
                )
            }
            Self::UnsupportedBinaryVersion(err) => {
                write!(f, "worker binary version rejected: {err}")
            }
            Self::BinaryVersionMismatch { declared, hello } => {
                write!(
                    f,
                    "worker binary version mismatch: join declared {declared}, hello reported {hello}"
                )
            }
            Self::RolloutWindowRegression { current, attempted } => {
                write!(
                    f,
                    "cannot regress rollout window from {current} to {attempted}"
                )
            }
            Self::HardwareVerificationFailed(err) => {
                write!(f, "worker hello hardware verification failed: {err}")
            }
        }
    }
}

impl std::error::Error for JoinAdmissionError {}

/// Verified worker identity and frozen [`MachineRegistry`] hardware profile
/// produced by [`WorkerJoinAdmissionPolicy::verify_worker_join`].
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedWorkerProfile {
    /// Authenticated SPIFFE identity of the worker.
    pub spiffe_id: SvidId,
    /// Worker identifier segment extracted from `region/<r>/worker/<id>`.
    pub spiffe_worker_id: String,
    /// Verified scheduling region from the worker's SPIFFE identity.
    pub region: String,
    /// Verified frozen [`MachineProfile`] from [`MachineRegistry`].
    pub profile: MachineProfile,
    /// Full frozen [`MachineCatalogEntry`] (provider, `cpu_class`, capabilities, NUMA, pricing).
    pub catalog_entry: MachineCatalogEntry,
    /// Observed CPU ISA capability bitmask (verified superset of `catalog_entry.cpu_caps_mask`).
    pub observed_cpu_caps_mask: u64,
    /// Observed usable RAM in MiB.
    pub observed_ram_mib: u64,
    /// Observed ephemeral disk capacity in MiB.
    pub observed_disk_mib: u64,
    /// Observed NUMA node count.
    pub observed_numa_nodes: u16,
    /// Verified monotonic `vN` binary version of the worker.
    pub binary_version: BinaryVersion,
    /// SHA-256 digest of the [`MachineRegistry`] that verified this worker.
    pub registry_digest: [u8; 32],
    /// Baseline normalized single-core CPU performance score.
    pub cpu_perf_score: f32,
}

impl VerifiedWorkerProfile {
    /// Returns the protocol [`HostArch`] corresponding to `self.profile.arch`.
    #[inline]
    pub fn host_arch(&self) -> Option<HostArch> {
        ami_str_to_host_arch(&self.profile.arch)
    }

    /// Reference hourly price in millicents (`100_000` = $1.00/hr) for `tier`.
    ///
    /// For `Spot`/`Batch`, uses `hourly_spot_millicents` when configured (`> 0`),
    /// otherwise falls back to `hourly_on_demand_millicents` (for example on bare-metal).
    #[inline]
    pub const fn hourly_cost_millicents(&self, tier: JobTier) -> u64 {
        match tier {
            JobTier::OnDemand => self.catalog_entry.hourly_on_demand_millicents,
            JobTier::Spot | JobTier::Batch => {
                if self.catalog_entry.hourly_spot_millicents > 0 {
                    self.catalog_entry.hourly_spot_millicents
                } else {
                    self.catalog_entry.hourly_on_demand_millicents
                }
            }
        }
    }

    /// Builds a scheduler [`WorkerHardwareProfile`] directly from this verified
    /// catalog profile for use in [`crate::bursting::WorkerCapacityLedger`].
    pub fn to_worker_hardware_profile(
        &self,
        worker_id: WorkerId,
        reclaimable: bool,
        draining: bool,
        sensitive_numa_isolated: bool,
    ) -> Option<WorkerHardwareProfile> {
        let arch = self.host_arch()?;
        Some(WorkerHardwareProfile {
            vivid: false,
            vivid_partial_restore: false,
            worker_id,
            arch,
            cpu_caps: self.observed_cpu_caps_mask,
            cpu_perf_score: self.cpu_perf_score,
            gpu_kind: self.profile.gpu_kind.clone(),
            gpu_total: self.profile.gpu_count,
            region: self.region.clone(),
            reclaimable,
            draining,
            sensitive_numa_isolated: sensitive_numa_isolated
                && self.catalog_entry.sensitive_pool_eligible,
            allocatable_cpu_millis: self.profile.cpu_millis,
            allocatable_ram_mib: self.observed_ram_mib,
            allocatable_disk_mib: self.observed_disk_mib,
        })
    }
}

/// Scheduler-side worker join admission policy combining:
/// - SPIFFE SVID role/trust-domain/region enforcement (`rvisor-infra-svid`),
/// - atomic `N`/`N-1` [`VersionRolloutWindow`] enforcement, and
/// - sub-microsecond frozen [`MachineRegistry`] verification (`rvisor-infra-ami`).
pub struct WorkerJoinAdmissionPolicy {
    registry: MachineRegistry,
    rollout_window: RwLock<VersionRolloutWindow>,
    tolerances: VerifyTolerances,
    trust_domain: String,
    region: String,
}

impl WorkerJoinAdmissionPolicy {
    /// Creates an admission policy backed by [`MachineRegistry::builtin`] and
    /// default [`VerifyTolerances`].
    pub fn new(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        rollout_window: VersionRolloutWindow,
    ) -> Self {
        Self::with_registry(
            trust_domain,
            region,
            rollout_window,
            MachineRegistry::builtin(),
        )
    }

    /// Creates an admission policy backed by an explicit [`MachineRegistry`].
    pub fn with_registry(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        rollout_window: VersionRolloutWindow,
        registry: MachineRegistry,
    ) -> Self {
        Self {
            registry,
            rollout_window: RwLock::new(rollout_window),
            tolerances: VerifyTolerances::default(),
            trust_domain: trust_domain.into(),
            region: region.into(),
        }
    }

    /// Overrides the hardware tolerance bounds used during `Hello` verification.
    pub const fn with_tolerances(mut self, tolerances: VerifyTolerances) -> Self {
        self.tolerances = tolerances;
        self
    }

    /// Frozen [`MachineRegistry`] backing this policy.
    #[inline]
    pub fn registry(&self) -> &MachineRegistry {
        &self.registry
    }

    /// Expected SPIFFE trust domain.
    #[inline]
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Expected scheduling region.
    #[inline]
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Current active [`VersionRolloutWindow`].
    #[inline]
    pub fn rollout_window(&self) -> VersionRolloutWindow {
        *self
            .rollout_window
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Atomically advances the `N`/`N-1` rollout window to `new_current`.
    ///
    /// Rejects invalid (`v0`) versions or regressions (`new_current < current`).
    pub fn advance_rollout_window(
        &self,
        new_current: BinaryVersion,
    ) -> Result<VersionRolloutWindow, JoinAdmissionError> {
        let next_window = VersionRolloutWindow::n_minus_one(new_current)
            .map_err(JoinAdmissionError::UnsupportedBinaryVersion)?;
        let mut guard = self
            .rollout_window
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if new_current < guard.current() {
            return Err(JoinAdmissionError::RolloutWindowRegression {
                current: guard.current(),
                attempted: new_current,
            });
        }
        *guard = next_window;
        Ok(next_window)
    }

    /// Atomically replaces the active [`VersionRolloutWindow`] (e.g. for explicit rollback).
    pub fn set_rollout_window(&self, window: VersionRolloutWindow) {
        let mut guard = self
            .rollout_window
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = window;
    }

    /// Verifies a joining worker's SPIFFE identity, binary version, and fast
    /// `Hello` hardware facts against the frozen [`MachineRegistry`].
    pub fn verify_worker_join(
        &self,
        peer_spiffe_id: &SvidId,
        worker_binary_version: BinaryVersion,
        hello: &HostHardwareFacts,
    ) -> Result<VerifiedWorkerProfile, JoinAdmissionError> {
        // 1. Verify SPIFFE trust domain, Worker role, and region.
        if peer_spiffe_id.trust_domain != self.trust_domain {
            return Err(JoinAdmissionError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: peer_spiffe_id.trust_domain.clone(),
            });
        }
        let role = peer_spiffe_id
            .role()
            .map_err(JoinAdmissionError::InvalidSvidRole)?;
        let (peer_region, spiffe_worker_id) = match role {
            SvidRole::Worker { region, id } => (region, id),
            other => {
                return Err(JoinAdmissionError::UnauthorizedRole {
                    actual: other.kind(),
                });
            }
        };
        if peer_region != self.region {
            return Err(JoinAdmissionError::RegionMismatch {
                expected: self.region.clone(),
                actual: peer_region,
            });
        }

        // 2. Verify monotonic N / N-1 binary version rollout window.
        let window = self.rollout_window();
        window
            .check(worker_binary_version)
            .map_err(JoinAdmissionError::UnsupportedBinaryVersion)?;
        if hello.binary_version != worker_binary_version {
            return Err(JoinAdmissionError::BinaryVersionMismatch {
                declared: worker_binary_version,
                hello: hello.binary_version,
            });
        }

        // 3. Verify sysfs/CPUID/PCI hello facts against the frozen MachineRegistry.
        let tolerances = self.tolerances.with_allowed_versions(window);
        let verified = self
            .registry
            .verify_hello_facts(hello, &tolerances)
            .map_err(JoinAdmissionError::HardwareVerificationFailed)?;

        let cpu_perf_score = verified.entry.profile.cpu_perf_score;
        let profile = verified.entry.profile.clone();

        Ok(VerifiedWorkerProfile {
            spiffe_id: peer_spiffe_id.clone(),
            spiffe_worker_id,
            region: peer_region,
            profile,
            catalog_entry: verified.entry,
            observed_cpu_caps_mask: verified.observed_cpu_caps_mask,
            observed_ram_mib: verified.observed_ram_mib,
            observed_disk_mib: verified.observed_disk_mib,
            observed_numa_nodes: verified.observed_numa_nodes,
            binary_version: verified.binary_version,
            registry_digest: verified.registry_digest,
            cpu_perf_score,
        })
    }
}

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

/// Optional catalog-level placement requirements evaluated by [`AmiCatalogFilterHook`].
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
    pub perf_score_milli: u64,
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
) -> (u64, u64) {
    let clamped_perf = if cpu_perf_score.is_finite() && cpu_perf_score > 0.0 {
        cpu_perf_score
    } else {
        0.0
    };
    let perf_score_milli = (f64::from(clamped_perf) * 1_000.0).round() as u64;
    let denom = u128::from(hourly_cost_millicents.max(1));

    // Performance component: 1_000 points per milli-perf unit (1.5x -> 1_500_000).
    let perf_points = u128::from(perf_score_milli).saturating_mul(1_000);
    // Cost-efficiency component: perf_score_milli * 100_000_000 / hourly_cost_millicents.
    let cost_eff_points = u128::from(perf_score_milli).saturating_mul(100_000_000) / denom;

    let total = perf_points.saturating_add(cost_eff_points);
    let score = u64::try_from(total).unwrap_or(u64::MAX);
    (score, perf_score_milli)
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
            let (score, perf_score_milli) =
                compute_catalog_worker_score(verified.cpu_perf_score, hourly_cost_millicents);

            scored.push(CatalogScoredWorker {
                worker_id: wid,
                score,
                perf_score_milli,
                hourly_cost_millicents,
            });
        }

        // Strict deterministic ordering: highest score, highest perf, lowest cost, lowest worker_id.
        scored.sort_by_key(|c| {
            (
                Reverse(c.score),
                Reverse(c.perf_score_milli),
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
