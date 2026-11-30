#![forbid(unsafe_code)]

//! Minimal worker machine image (AMI) build/hillclimbing ops and the offline frozen Machine
//! Registry (`rvisor-infra-ami`).
//!
//! Hyperscaler instance types and bare-metal machine classes are profiled offline so the
//! autoscaler knows exact capacity (`cpu`, `ram`, `disk`, `gpus`, `cpu_caps`, NUMA geometry,
//! baseline `cpu_perf` score) up front without boot-time benchmarking. Workers report fast
//! sysfs/CPUID/PCI facts at `Hello` purely to verify against the registry. Owned by the `control`
//! swath.

/// Frozen offline profile for a hyperscaler instance type or bare-metal machine class.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineProfile {
    /// Cloud-provider instance type or bare-metal class name (for example, `"c7g.8xlarge"`).
    pub machine_type: String,
    /// CPU architecture (for example, `"x86_64"` or `"aarch64"`).
    pub arch: String,
    /// Allocatable vCPUs (in millicores).
    pub cpu_millis: u32,
    /// Allocatable memory in MiB.
    pub ram_mib: u64,
    /// Allocatable local ephemeral disk in MiB.
    pub disk_mib: u64,
    /// Baseline normalized CPU performance score (for example, `1.0` baseline, `1.5` Zen 5).
    pub cpu_perf_score: f32,
    /// Number of NUMA nodes available for isolated `sensitive` job slicing.
    pub numa_nodes: u16,
    /// GPU model identifier, if present.
    pub gpu_kind: Option<String>,
    /// Number of GPUs attached to this machine class.
    pub gpu_count: u16,
}

/// Exact monotonic integer binary version (`vN`, for example `v1`, `v42`) shared across worker,
/// warden, and control-plane binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BinaryVersion(pub u64);

impl core::fmt::Display for BinaryVersion {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "v{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_binary_version() {
        assert_eq!(BinaryVersion(1).to_string(), "v1");
        assert_eq!(BinaryVersion(42).to_string(), "v42");
    }
}
