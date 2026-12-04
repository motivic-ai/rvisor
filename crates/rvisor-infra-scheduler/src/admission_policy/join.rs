use std::fmt;
use std::sync::RwLock;

use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, BinaryVersion, HelloVerifyError, HostHardwareFacts,
    MachineCatalogEntry, MachineProfile, MachineRegistry, VerifyTolerances, VersionRolloutWindow,
    VersionSkewError,
};
use rvisor_infra_svid::{SvidError, SvidId, SvidRole, SvidRoleKind};
use rvisor_protocol::{HostArch, JobTier, WorkerId};

use crate::bursting::WorkerHardwareProfile;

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
    pub observed_memory_mib: u64,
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
            allocatable_memory_mib: self.observed_memory_mib,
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
            observed_memory_mib: verified.observed_ram_mib,
            observed_disk_mib: verified.observed_disk_mib,
            observed_numa_nodes: verified.observed_numa_nodes,
            binary_version: verified.binary_version,
            registry_digest: verified.registry_digest,
            cpu_perf_score,
        })
    }
}
