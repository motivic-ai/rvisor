use std::fmt;

use rvisor_protocol::{GpuClass, HostArch, JobRuntime, JobTier};

/// Minimum and default requested/limit vCPU in milli-vCPUs (`0.125 vCPU`).
pub const MIN_VCPUS_MILLIS: u32 = 125;
/// Minimum and default requested/limit RAM in MiB (`256 MiB`).
pub const MIN_RAM_MIB: u64 = 256;
/// Default ephemeral disk request in MiB (`10 GiB`).
pub const DEFAULT_DISK_MIB: u64 = 10_240;
/// Default fixed capacity of the core-owned per-job raw observation ring buffer.
pub const DEFAULT_MAX_OBSERVATIONS: usize = 64;

/// Basis-point denominator (`100.00%`).
pub const BPS_SCALE: u64 = 10_000;

/// Validation error returned by [`JobPlacementConstraints::validate`].
#[derive(Clone, Debug, PartialEq)]
pub enum ConstraintError {
    VcpusBelowMinimum { requested: u32, min: u32 },
    VcpusLimitBelowRequested { requested: u32, limit: u32 },
    RamBelowMinimum { requested: u64, min: u64 },
    RamLimitBelowRequested { requested: u64, limit: u64 },
    SensitiveCannotBurst,
    InvalidCpuPerfScore(f32),
    GpuCountWithoutKind(u16),
    EmptyRegion,
}

impl fmt::Display for ConstraintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VcpusBelowMinimum { requested, min } => {
                write!(f, "vcpus_requested_millis {requested} below minimum {min}")
            }
            Self::VcpusLimitBelowRequested { requested, limit } => write!(
                f,
                "vcpus_limit_millis {limit} below vcpus_requested_millis {requested}"
            ),
            Self::RamBelowMinimum { requested, min } => {
                write!(f, "ram_requested_mib {requested} below minimum {min}")
            }
            Self::RamLimitBelowRequested { requested, limit } => write!(
                f,
                "ram_limit_mib {limit} below ram_requested_mib {requested}"
            ),
            Self::SensitiveCannotBurst => {
                write!(
                    f,
                    "sensitive jobs must be non-bursting (limit == requested)"
                )
            }
            Self::InvalidCpuPerfScore(score) => {
                write!(
                    f,
                    "min_cpu_perf_score must be finite and >= 0.0, got {score}"
                )
            }
            Self::GpuCountWithoutKind(count) => {
                write!(f, "gpu_count={count} requires gpu_kind or gpu_exact_class")
            }
            Self::EmptyRegion => write!(f, "region must not be empty"),
        }
    }
}

impl std::error::Error for ConstraintError {}

/// Rich job placement constraints for two-ledger bursting and hardware matching.
#[derive(Clone, Debug, PartialEq)]
pub struct JobPlacementConstraints {
    pub tier: JobTier,
    pub runtime: JobRuntime,
    /// Guaranteed/baseline CPU in milli-vCPUs (`>= 125`).
    pub vcpus_requested_millis: u32,
    /// Burst ceiling CPU in milli-vCPUs (`>= vcpus_requested_millis`).
    pub vcpus_limit_millis: u32,
    /// Guaranteed/baseline RAM in MiB (`>= 256`).
    pub ram_requested_mib: u64,
    /// Burst ceiling RAM in MiB (`>= ram_requested_mib`).
    pub ram_limit_mib: u64,
    /// Required ephemeral disk in MiB (default `10_240` = 10 GiB).
    pub disk_mib: u64,
    pub arch: HostArch,
    /// Required CPU feature bitmask (must be a subset of worker `cpu_caps`).
    pub cpu_caps: u64,
    /// Minimum required single-core CPU performance score.
    pub min_cpu_perf_score: f32,
    /// Optional required GPU model identifier (e.g. `"h100"`, `"l40s"`).
    pub gpu_kind: Option<String>,
    /// Number of required GPUs (`0` for CPU-only jobs).
    pub gpu_count: u16,
    /// Optional exact GPU class required (e.g. for GPU snapshot restore).
    pub gpu_exact_class: Option<GpuClass>,
    /// Target scheduling region.
    pub region: String,
    /// When `true`, job must be non-bursting and placed exclusively onto
    /// `sensitive_numa_isolated` workers.
    pub sensitive: bool,
}

impl Default for JobPlacementConstraints {
    fn default() -> Self {
        Self {
            tier: JobTier::OnDemand,
            runtime: JobRuntime::Rvisor,
            vcpus_requested_millis: MIN_VCPUS_MILLIS,
            vcpus_limit_millis: MIN_VCPUS_MILLIS,
            ram_requested_mib: MIN_RAM_MIB,
            ram_limit_mib: MIN_RAM_MIB,
            disk_mib: DEFAULT_DISK_MIB,
            arch: HostArch::X86_64,
            cpu_caps: 0,
            min_cpu_perf_score: 0.0,
            gpu_kind: None,
            gpu_count: 0,
            gpu_exact_class: None,
            region: "us-east-1".to_string(),
            sensitive: false,
        }
    }
}

impl JobPlacementConstraints {
    /// Returns `true` when the job's CPU or RAM limit exceeds its requested baseline.
    #[inline]
    pub const fn is_bursting(&self) -> bool {
        self.vcpus_limit_millis > self.vcpus_requested_millis
            || self.ram_limit_mib > self.ram_requested_mib
    }

    /// Returns `true` if this job's tier reserves `guaranteed_free` capacity.
    #[inline]
    pub const fn consumes_guaranteed_ledger(&self) -> bool {
        match self.tier {
            JobTier::OnDemand => true,
            JobTier::Spot | JobTier::Batch => false,
        }
    }

    /// Returns a stable runtime tag using an exhaustive match over [`JobRuntime`].
    #[inline]
    pub const fn runtime_tag(&self) -> u8 {
        match self.runtime {
            JobRuntime::Rvisor => 0,
            JobRuntime::Bare => 1,
            JobRuntime::Vivid => 2,
        }
    }

    /// Validates all numeric bounds and the `sensitive` non-bursting invariant.
    pub fn validate(&self) -> Result<(), ConstraintError> {
        if self.vcpus_requested_millis < MIN_VCPUS_MILLIS {
            return Err(ConstraintError::VcpusBelowMinimum {
                requested: self.vcpus_requested_millis,
                min: MIN_VCPUS_MILLIS,
            });
        }
        if self.vcpus_limit_millis < self.vcpus_requested_millis {
            return Err(ConstraintError::VcpusLimitBelowRequested {
                requested: self.vcpus_requested_millis,
                limit: self.vcpus_limit_millis,
            });
        }
        if self.ram_requested_mib < MIN_RAM_MIB {
            return Err(ConstraintError::RamBelowMinimum {
                requested: self.ram_requested_mib,
                min: MIN_RAM_MIB,
            });
        }
        if self.ram_limit_mib < self.ram_requested_mib {
            return Err(ConstraintError::RamLimitBelowRequested {
                requested: self.ram_requested_mib,
                limit: self.ram_limit_mib,
            });
        }
        if self.sensitive && self.is_bursting() {
            return Err(ConstraintError::SensitiveCannotBurst);
        }
        if !self.min_cpu_perf_score.is_finite() || self.min_cpu_perf_score < 0.0 {
            return Err(ConstraintError::InvalidCpuPerfScore(
                self.min_cpu_perf_score,
            ));
        }
        if self.gpu_count > 0 && self.gpu_kind.is_none() && self.gpu_exact_class.is_none() {
            return Err(ConstraintError::GpuCountWithoutKind(self.gpu_count));
        }
        if self.region.is_empty() {
            return Err(ConstraintError::EmptyRegion);
        }
        // Exhaustive validation touchpoint for runtime and tier enums.
        let _runtime_ok = match self.runtime {
            JobRuntime::Rvisor | JobRuntime::Bare | JobRuntime::Vivid => true,
        };
        let _tier_ok = match self.tier {
            JobTier::OnDemand | JobTier::Spot | JobTier::Batch => true,
        };
        Ok(())
    }
}
