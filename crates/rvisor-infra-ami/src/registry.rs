//! Offline frozen Machine Registry mapping hyperscaler instance types and bare-metal machine
//! classes to deterministic hardware profiles, NUMA/chiplet geometry, capability masks, and
//! baseline `cpu_perf` scores.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use sha2::{Digest as _, Sha256};

/// Canonical x86-64 architecture identifier.
pub const ARCH_X86_64: &str = "x86_64";
/// Canonical 64-bit ARM architecture identifier.
pub const ARCH_AARCH64: &str = "aarch64";

/// CPU capability bitflags used in [`MachineCatalogEntry::cpu_caps_mask`] and worker `Hello`
/// verification.
///
/// Bits `0..32` are reserved for x86-64 ISA extensions; bits `32..64` are reserved for aarch64
/// ISA extensions so masks are unambiguous even before checking `arch`.
pub mod cpu_caps {
    /// x86-64 SSE4.2 instructions.
    pub const X86_SSE4_2: u64 = 1 << 0;
    /// x86-64 AES-NI instructions.
    pub const X86_AES_NI: u64 = 1 << 1;
    /// x86-64 PCLMULQDQ carry-less multiplication.
    pub const X86_PCLMULQDQ: u64 = 1 << 2;
    /// x86-64 AVX2 256-bit vector instructions.
    pub const X86_AVX2: u64 = 1 << 3;
    /// x86-64 AVX-512 Foundation (`avx512f`).
    pub const X86_AVX512F: u64 = 1 << 4;
    /// x86-64 AVX-512 Vector Neural Network Instructions (`avx512_vnni`).
    pub const X86_AVX512_VNNI: u64 = 1 << 5;
    /// x86-64 AVX-512 BFloat16 (`avx512_bf16`).
    pub const X86_AVX512_BF16: u64 = 1 << 6;
    /// x86-64 Intel AMX tile matrix extensions (`amx_tile`).
    pub const X86_AMX_TILE: u64 = 1 << 7;

    /// aarch64 Advanced SIMD (`asimd` / NEON).
    pub const ARM64_NEON: u64 = 1 << 32;
    /// aarch64 Cryptographic AES instructions.
    pub const ARM64_CRYPTO_AES: u64 = 1 << 33;
    /// aarch64 Large System Extensions (`atomics` / LSE).
    pub const ARM64_LSE: u64 = 1 << 34;
    /// aarch64 Int8 dot-product instructions (`asimddp`).
    pub const ARM64_DOTPROD: u64 = 1 << 35;
    /// aarch64 BFloat16 instructions (`bf16`).
    pub const ARM64_BF16: u64 = 1 << 36;
    /// aarch64 Scalable Vector Extension (`sve`).
    pub const ARM64_SVE: u64 = 1 << 37;
    /// aarch64 Scalable Vector Extension v2 (`sve2`).
    pub const ARM64_SVE2: u64 = 1 << 38;

    /// Common baseline x86-64 feature set (Zen 3+ / Ice Lake+).
    pub const X86_BASELINE: u64 = X86_SSE4_2 | X86_AES_NI | X86_PCLMULQDQ | X86_AVX2;
    /// AVX-512 + VNNI + BF16 feature set (Zen 4 / Zen 5 / Sapphire Rapids / Emerald Rapids).
    pub const X86_AVX512_AI: u64 = X86_BASELINE | X86_AVX512F | X86_AVX512_VNNI | X86_AVX512_BF16;
    /// Common baseline aarch64 server feature set (Graviton3+).
    pub const ARM64_GRAVITON3_SET: u64 =
        ARM64_NEON | ARM64_CRYPTO_AES | ARM64_LSE | ARM64_DOTPROD | ARM64_BF16 | ARM64_SVE;
    /// Next-gen aarch64 Neoverse V2 feature set (Graviton4 / Axion).
    pub const ARM64_NEOVERSE_V2_SET: u64 = ARM64_GRAVITON3_SET | ARM64_SVE2;
}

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

impl MachineProfile {
    /// Allocatable whole vCPUs derived from `cpu_millis` (`cpu_millis / 1000`).
    pub const fn vcpus(&self) -> u32 {
        self.cpu_millis / 1000
    }
}

/// Infrastructure provider supplying a machine class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CloudProvider {
    /// Amazon Web Services EC2.
    Aws,
    /// Google Cloud Platform Compute Engine.
    Gcp,
    /// Reserved / colocation bare-metal hardware.
    BareMetal,
}

impl CloudProvider {
    /// Stable lowercase wire identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Aws => "aws",
            Self::Gcp => "gcp",
            Self::BareMetal => "bare-metal",
        }
    }
}

impl fmt::Display for CloudProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CloudProvider {
    type Err = RegistryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "aws" => Ok(Self::Aws),
            "gcp" => Ok(Self::Gcp),
            "bare-metal" | "bare_metal" | "baremetal" => Ok(Self::BareMetal),
            other => Err(RegistryError::InvalidProvider(other.to_owned())),
        }
    }
}

/// NUMA and chiplet topology for a machine class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NumaGeometry {
    /// Number of NUMA domains exposed to the host OS.
    pub nodes: u16,
    /// Allocatable vCPUs / logical cores per NUMA node.
    pub cores_per_node: u16,
    /// Allocatable RAM in MiB per NUMA node.
    pub ram_mib_per_node: u64,
    /// Number of CPU chiplets (CCDs / dies) per NUMA node.
    pub chiplets_per_node: u16,
}

impl NumaGeometry {
    /// Total chiplet count across all NUMA nodes.
    pub const fn total_chiplets(self) -> u16 {
        self.nodes.saturating_mul(self.chiplets_per_node)
    }
}

/// Full offline catalog entry combining [`MachineProfile`] with provider, capability, topology,
/// isolation-pool, and pricing metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineCatalogEntry {
    /// Core capacity and performance profile.
    pub profile: MachineProfile,
    /// Infrastructure provider for this machine class.
    pub provider: CloudProvider,
    /// Logical CPU microarchitecture class (for example `"zen5"`, `"graviton4"`, `"sapphire-rapids"`).
    pub cpu_class: String,
    /// Bitmask of CPU ISA capabilities from [`cpu_caps`].
    pub cpu_caps_mask: u64,
    /// NUMA and chiplet geometry.
    pub numa_topology: NumaGeometry,
    /// Total CPU chiplet count on the machine.
    pub chiplet_count: u16,
    /// Whether this machine class is eligible for isolated `sensitive` NUMA pool placement.
    pub sensitive_pool_eligible: bool,
    /// Reference hourly on-demand price in millicents (`100_000` = $1.00/hr).
    pub hourly_on_demand_millicents: u64,
    /// Reference hourly spot price in millicents (`0` if spot is not offered, e.g. bare-metal).
    pub hourly_spot_millicents: u64,
}

/// Alias for [`MachineCatalogEntry`].
pub type MachineSpec = MachineCatalogEntry;

impl MachineCatalogEntry {
    /// Machine type name (`self.profile.machine_type`).
    pub fn machine_type(&self) -> &str {
        &self.profile.machine_type
    }

    /// CPU architecture (`self.profile.arch`).
    pub fn arch(&self) -> &str {
        &self.profile.arch
    }

    /// Allocatable whole vCPUs (`self.profile.vcpus()`).
    pub const fn vcpus(&self) -> u32 {
        self.profile.vcpus()
    }

    /// Returns `true` if this machine class has a non-zero spot price configured.
    pub const fn supports_spot(&self) -> bool {
        self.hourly_spot_millicents > 0
    }
}

/// Resolved scheduling requirements for a symbolic `cpu_class` alias (for example `"zen5"`).
#[derive(Debug, Clone, PartialEq)]
pub struct CpuClassRequirement {
    /// Canonical lowercase class name.
    pub class_name: String,
    /// Required architecture, if the class is architecture-specific.
    pub arch: Option<String>,
    /// Minimum normalized `cpu_perf_score` required to satisfy this class.
    pub min_cpu_perf_score: f32,
    /// Minimum required CPU capability bitmask from [`cpu_caps`].
    pub required_cpu_caps_mask: u64,
}

/// Resolve a symbolic `cpu_class` alias (for example `"zen5"`, `"graviton4"`, `"baseline"`) into
/// its minimum `cpu_perf_score` and required `cpu_caps_mask`.
///
/// Matching is ASCII case-insensitive.
pub fn resolve_cpu_class(class_name: &str) -> Option<CpuClassRequirement> {
    let normalized = class_name.trim().to_ascii_lowercase();
    let (canonical, arch, min_perf, caps) = match normalized.as_str() {
        "baseline" => ("baseline", None, 1.0, 0),
        "zen3" => ("zen3", Some(ARCH_X86_64), 1.1, cpu_caps::X86_BASELINE),
        "zen4" => ("zen4", Some(ARCH_X86_64), 1.25, cpu_caps::X86_AVX512_AI),
        "zen5" => ("zen5", Some(ARCH_X86_64), 1.5, cpu_caps::X86_AVX512_AI),
        "sapphire-rapids" | "sapphire_rapids" => (
            "sapphire-rapids",
            Some(ARCH_X86_64),
            1.15,
            cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE,
        ),
        "emerald-rapids" | "emerald_rapids" => (
            "emerald-rapids",
            Some(ARCH_X86_64),
            1.2,
            cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE,
        ),
        "graviton3" => (
            "graviton3",
            Some(ARCH_AARCH64),
            1.0,
            cpu_caps::ARM64_GRAVITON3_SET,
        ),
        "graviton4" => (
            "graviton4",
            Some(ARCH_AARCH64),
            1.3,
            cpu_caps::ARM64_NEOVERSE_V2_SET,
        ),
        "axion" => (
            "axion",
            Some(ARCH_AARCH64),
            1.25,
            cpu_caps::ARM64_NEOVERSE_V2_SET,
        ),
        _ => return None,
    };

    Some(CpuClassRequirement {
        class_name: canonical.to_owned(),
        arch: arch.map(str::to_owned),
        min_cpu_perf_score: min_perf,
        required_cpu_caps_mask: caps,
    })
}

/// Filter criteria for querying a [`MachineRegistry`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MachineQuery {
    /// Required architecture (`"x86_64"` or `"aarch64"`).
    pub arch: Option<String>,
    /// Minimum baseline `cpu_perf_score`.
    pub min_cpu_perf: Option<f32>,
    /// Required CPU capability bitmask (every set bit must be present).
    pub cpu_caps: u64,
    /// Required GPU model identifier (for example `"nvidia-h100"`).
    pub gpu_kind: Option<String>,
    /// Minimum required GPU count (`None` matches any GPU count, including 0).
    pub min_gpu_count: Option<u16>,
    /// If `true`, return only `sensitive_pool_eligible` machine classes.
    pub sensitive: bool,
    /// Optional provider filter.
    pub provider: Option<CloudProvider>,
    /// Optional symbolic `cpu_class` filter (resolved via `resolve_cpu_class`).
    pub cpu_class: Option<String>,
}

impl MachineQuery {
    /// Create an empty query matching all catalog entries.
    pub fn new() -> Self {
        Self::default()
    }

    /// Restrict to a specific architecture.
    pub fn with_arch(mut self, arch: impl Into<String>) -> Self {
        self.arch = Some(arch.into());
        self
    }

    /// Restrict to entries with `cpu_perf_score >= min_cpu_perf`.
    pub fn with_min_cpu_perf(mut self, min_cpu_perf: f32) -> Self {
        self.min_cpu_perf = Some(min_cpu_perf);
        self
    }

    /// Require all bits in `cpu_caps` to be present.
    pub fn with_cpu_caps(mut self, cpu_caps: u64) -> Self {
        self.cpu_caps |= cpu_caps;
        self
    }

    /// Require a specific GPU model and minimum count.
    pub fn with_gpu(mut self, kind: impl Into<String>, min_count: u16) -> Self {
        self.gpu_kind = Some(kind.into());
        self.min_gpu_count = Some(min_count);
        self
    }

    /// Require `sensitive_pool_eligible == true`.
    pub fn with_sensitive(mut self, sensitive: bool) -> Self {
        self.sensitive = sensitive;
        self
    }

    /// Restrict to a specific [`CloudProvider`].
    pub fn with_provider(mut self, provider: CloudProvider) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Restrict to machines satisfying a symbolic `cpu_class` (for example `"zen5"`).
    pub fn with_cpu_class(mut self, cpu_class: impl Into<String>) -> Self {
        self.cpu_class = Some(cpu_class.into());
        self
    }
}

/// Validation error returned when constructing a [`MachineRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    /// Two entries declared the same `machine_type`.
    DuplicateMachineType(String),
    /// Provider string was unrecognized.
    InvalidProvider(String),
    /// An entry violated a structural invariant.
    InvalidEntry {
        machine_type: String,
        reason: &'static str,
    },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateMachineType(mt) => write!(f, "duplicate machine_type '{mt}'"),
            Self::InvalidProvider(p) => write!(f, "unknown cloud provider '{p}'"),
            Self::InvalidEntry {
                machine_type,
                reason,
            } => write!(
                f,
                "invalid machine catalog entry '{machine_type}': {reason}"
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

/// Deterministic, frozen offline catalog of supported machine classes.
///
/// Entries are keyed by `machine_type` in a [`BTreeMap`] so iteration order, query output, and
/// [`Self::registry_digest`] are strictly deterministic across hosts and builds.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineRegistry {
    entries: BTreeMap<String, MachineCatalogEntry>,
    digest: [u8; 32],
}

impl MachineRegistry {
    /// Construct a validated [`MachineRegistry`] from an explicit list of catalog entries.
    pub fn new(entries: Vec<MachineCatalogEntry>) -> Result<Self, RegistryError> {
        let mut map = BTreeMap::new();
        for entry in entries {
            validate_entry(&entry)?;
            let key = entry.profile.machine_type.clone();
            if map.insert(key.clone(), entry).is_some() {
                return Err(RegistryError::DuplicateMachineType(key));
            }
        }
        let digest = compute_registry_digest(&map);
        Ok(Self {
            entries: map,
            digest,
        })
    }

    /// Return the built-in frozen machine catalog covering AWS, GCP, and bare-metal profiles.
    pub fn builtin() -> Self {
        let entries = vec![
            // AWS Graviton3 (baseline aarch64)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "c7g.8xlarge".to_owned(),
                    arch: ARCH_AARCH64.to_owned(),
                    cpu_millis: 32_000,
                    ram_mib: 65_536,
                    disk_mib: 204_800,
                    cpu_perf_score: 1.0,
                    numa_nodes: 1,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::Aws,
                cpu_class: "graviton3".to_owned(),
                cpu_caps_mask: cpu_caps::ARM64_GRAVITON3_SET,
                numa_topology: NumaGeometry {
                    nodes: 1,
                    cores_per_node: 32,
                    ram_mib_per_node: 65_536,
                    chiplets_per_node: 1,
                },
                chiplet_count: 1,
                sensitive_pool_eligible: false,
                hourly_on_demand_millicents: 116_000,
                hourly_spot_millicents: 42_000,
            },
            // AWS Graviton4 (high-perf aarch64)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "c8g.16xlarge".to_owned(),
                    arch: ARCH_AARCH64.to_owned(),
                    cpu_millis: 64_000,
                    ram_mib: 131_072,
                    disk_mib: 409_600,
                    cpu_perf_score: 1.3,
                    numa_nodes: 1,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::Aws,
                cpu_class: "graviton4".to_owned(),
                cpu_caps_mask: cpu_caps::ARM64_NEOVERSE_V2_SET,
                numa_topology: NumaGeometry {
                    nodes: 1,
                    cores_per_node: 64,
                    ram_mib_per_node: 131_072,
                    chiplets_per_node: 1,
                },
                chiplet_count: 1,
                sensitive_pool_eligible: false,
                hourly_on_demand_millicents: 254_000,
                hourly_spot_millicents: 95_000,
            },
            // AWS Sapphire Rapids (x86_64 with AMX)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "c7i.8xlarge".to_owned(),
                    arch: ARCH_X86_64.to_owned(),
                    cpu_millis: 32_000,
                    ram_mib: 65_536,
                    disk_mib: 204_800,
                    cpu_perf_score: 1.15,
                    numa_nodes: 1,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::Aws,
                cpu_class: "sapphire-rapids".to_owned(),
                cpu_caps_mask: cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE,
                numa_topology: NumaGeometry {
                    nodes: 1,
                    cores_per_node: 32,
                    ram_mib_per_node: 65_536,
                    chiplets_per_node: 1,
                },
                chiplet_count: 1,
                sensitive_pool_eligible: false,
                hourly_on_demand_millicents: 142_800,
                hourly_spot_millicents: 54_000,
            },
            // AWS AMD EPYC Genoa (Zen 4)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "m7a.8xlarge".to_owned(),
                    arch: ARCH_X86_64.to_owned(),
                    cpu_millis: 32_000,
                    ram_mib: 131_072,
                    disk_mib: 204_800,
                    cpu_perf_score: 1.25,
                    numa_nodes: 1,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::Aws,
                cpu_class: "zen4".to_owned(),
                cpu_caps_mask: cpu_caps::X86_AVX512_AI,
                numa_topology: NumaGeometry {
                    nodes: 1,
                    cores_per_node: 32,
                    ram_mib_per_node: 131_072,
                    chiplets_per_node: 4,
                },
                chiplet_count: 4,
                sensitive_pool_eligible: false,
                hourly_on_demand_millicents: 185_500,
                hourly_spot_millicents: 68_000,
            },
            // AWS AMD EPYC Turin (Zen 5, dual-NUMA sensitive-eligible)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "m8a.16xlarge".to_owned(),
                    arch: ARCH_X86_64.to_owned(),
                    cpu_millis: 64_000,
                    ram_mib: 262_144,
                    disk_mib: 409_600,
                    cpu_perf_score: 1.5,
                    numa_nodes: 2,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::Aws,
                cpu_class: "zen5".to_owned(),
                cpu_caps_mask: cpu_caps::X86_AVX512_AI,
                numa_topology: NumaGeometry {
                    nodes: 2,
                    cores_per_node: 32,
                    ram_mib_per_node: 131_072,
                    chiplets_per_node: 4,
                },
                chiplet_count: 8,
                sensitive_pool_eligible: true,
                hourly_on_demand_millicents: 384_000,
                hourly_spot_millicents: 142_000,
            },
            // AWS NVIDIA L40S inference / graphics node
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "g6e.12xlarge".to_owned(),
                    arch: ARCH_X86_64.to_owned(),
                    cpu_millis: 48_000,
                    ram_mib: 393_216,
                    disk_mib: 3_623_936,
                    cpu_perf_score: 1.1,
                    numa_nodes: 1,
                    gpu_kind: Some("nvidia-l40s".to_owned()),
                    gpu_count: 4,
                },
                provider: CloudProvider::Aws,
                cpu_class: "zen3".to_owned(),
                cpu_caps_mask: cpu_caps::X86_BASELINE,
                numa_topology: NumaGeometry {
                    nodes: 1,
                    cores_per_node: 48,
                    ram_mib_per_node: 393_216,
                    chiplets_per_node: 6,
                },
                chiplet_count: 6,
                sensitive_pool_eligible: false,
                hourly_on_demand_millicents: 1_049_300,
                hourly_spot_millicents: 410_000,
            },
            // AWS NVIDIA H100 8x training/inference node
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "p5.48xlarge".to_owned(),
                    arch: ARCH_X86_64.to_owned(),
                    cpu_millis: 192_000,
                    ram_mib: 2_097_152,
                    disk_mib: 30_720_000,
                    cpu_perf_score: 1.15,
                    numa_nodes: 2,
                    gpu_kind: Some("nvidia-h100".to_owned()),
                    gpu_count: 8,
                },
                provider: CloudProvider::Aws,
                cpu_class: "zen3".to_owned(),
                cpu_caps_mask: cpu_caps::X86_BASELINE,
                numa_topology: NumaGeometry {
                    nodes: 2,
                    cores_per_node: 96,
                    ram_mib_per_node: 1_048_576,
                    chiplets_per_node: 6,
                },
                chiplet_count: 12,
                sensitive_pool_eligible: true,
                hourly_on_demand_millicents: 9_832_200,
                hourly_spot_millicents: 3_440_000,
            },
            // GCP Axion (Neoverse V2 aarch64)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "c4a-standard-32".to_owned(),
                    arch: ARCH_AARCH64.to_owned(),
                    cpu_millis: 32_000,
                    ram_mib: 131_072,
                    disk_mib: 204_800,
                    cpu_perf_score: 1.25,
                    numa_nodes: 1,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::Gcp,
                cpu_class: "axion".to_owned(),
                cpu_caps_mask: cpu_caps::ARM64_NEOVERSE_V2_SET,
                numa_topology: NumaGeometry {
                    nodes: 1,
                    cores_per_node: 32,
                    ram_mib_per_node: 131_072,
                    chiplets_per_node: 1,
                },
                chiplet_count: 1,
                sensitive_pool_eligible: false,
                hourly_on_demand_millicents: 129_000,
                hourly_spot_millicents: 46_000,
            },
            // GCP Emerald Rapids (x86_64 with AMX)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "c4-standard-32".to_owned(),
                    arch: ARCH_X86_64.to_owned(),
                    cpu_millis: 32_000,
                    ram_mib: 122_880,
                    disk_mib: 204_800,
                    cpu_perf_score: 1.2,
                    numa_nodes: 1,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::Gcp,
                cpu_class: "emerald-rapids".to_owned(),
                cpu_caps_mask: cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE,
                numa_topology: NumaGeometry {
                    nodes: 1,
                    cores_per_node: 32,
                    ram_mib_per_node: 122_880,
                    chiplets_per_node: 1,
                },
                chiplet_count: 1,
                sensitive_pool_eligible: false,
                hourly_on_demand_millicents: 162_000,
                hourly_spot_millicents: 58_000,
            },
            // Bare-metal Zen 5 (sensitive NUMA pool eligible)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "bm-zen5-32c".to_owned(),
                    arch: ARCH_X86_64.to_owned(),
                    cpu_millis: 32_000,
                    ram_mib: 262_144,
                    disk_mib: 1_835_008,
                    cpu_perf_score: 1.5,
                    numa_nodes: 2,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::BareMetal,
                cpu_class: "zen5".to_owned(),
                cpu_caps_mask: cpu_caps::X86_AVX512_AI,
                numa_topology: NumaGeometry {
                    nodes: 2,
                    cores_per_node: 16,
                    ram_mib_per_node: 131_072,
                    chiplets_per_node: 2,
                },
                chiplet_count: 4,
                sensitive_pool_eligible: true,
                hourly_on_demand_millicents: 110_000,
                hourly_spot_millicents: 0,
            },
            // Bare-metal Graviton4-class arm64 (sensitive NUMA pool eligible)
            MachineCatalogEntry {
                profile: MachineProfile {
                    machine_type: "bm-graviton4-32c".to_owned(),
                    arch: ARCH_AARCH64.to_owned(),
                    cpu_millis: 32_000,
                    ram_mib: 131_072,
                    disk_mib: 1_835_008,
                    cpu_perf_score: 1.3,
                    numa_nodes: 2,
                    gpu_kind: None,
                    gpu_count: 0,
                },
                provider: CloudProvider::BareMetal,
                cpu_class: "graviton4".to_owned(),
                cpu_caps_mask: cpu_caps::ARM64_NEOVERSE_V2_SET,
                numa_topology: NumaGeometry {
                    nodes: 2,
                    cores_per_node: 16,
                    ram_mib_per_node: 65_536,
                    chiplets_per_node: 1,
                },
                chiplet_count: 2,
                sensitive_pool_eligible: true,
                hourly_on_demand_millicents: 88_000,
                hourly_spot_millicents: 0,
            },
        ];

        Self::new(entries).expect("builtin MachineRegistry catalog must always be valid")
    }

    /// Look up a frozen catalog entry by exact `machine_type`.
    pub fn get(&self, machine_type: &str) -> Option<&MachineCatalogEntry> {
        self.entries.get(machine_type)
    }

    /// Iterate over all catalog entries in deterministic `machine_type` order.
    pub fn entries(&self) -> impl Iterator<Item = &MachineCatalogEntry> {
        self.entries.values()
    }

    /// Number of entries in this registry.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if this registry has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Deterministic SHA-256 fingerprint of the entire frozen catalog.
    ///
    /// Workers and the control plane compare this digest to guarantee both sides agree on the
    /// exact frozen registry revision.
    pub const fn registry_digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Resolve a symbolic `cpu_class` alias (for example `"zen5"`).
    ///
    /// Checks the built-in alias table first; if not found, derives requirements from any custom
    /// entries in this registry whose `cpu_class` matches case-insensitively.
    pub fn resolve_cpu_class(&self, class_name: &str) -> Option<CpuClassRequirement> {
        if let Some(req) = resolve_cpu_class(class_name) {
            return Some(req);
        }
        let normalized = class_name.trim().to_ascii_lowercase();
        let mut matched: Vec<&MachineCatalogEntry> = self
            .entries
            .values()
            .filter(|e| e.cpu_class.to_ascii_lowercase() == normalized)
            .collect();
        if matched.is_empty() {
            return None;
        }
        matched.sort_by(|a, b| a.profile.machine_type.cmp(&b.profile.machine_type));
        let first_arch = matched[0].profile.arch.clone();
        let same_arch = matched.iter().all(|e| e.profile.arch == first_arch);
        let min_perf = matched
            .iter()
            .map(|e| e.profile.cpu_perf_score)
            .fold(f32::INFINITY, f32::min);
        let common_caps = matched
            .iter()
            .fold(u64::MAX, |acc, e| acc & e.cpu_caps_mask);
        Some(CpuClassRequirement {
            class_name: normalized,
            arch: if same_arch { Some(first_arch) } else { None },
            min_cpu_perf_score: min_perf,
            required_cpu_caps_mask: common_caps,
        })
    }

    /// Query catalog entries matching all constraints in `filter`.
    ///
    /// Results are returned in deterministic `machine_type` order.
    pub fn query(&self, filter: &MachineQuery) -> Vec<&MachineCatalogEntry> {
        let class_req = match &filter.cpu_class {
            Some(class_name) => match self.resolve_cpu_class(class_name) {
                Some(req) => Some(req),
                None => return Vec::new(),
            },
            None => None,
        };

        let required_arch = filter
            .arch
            .as_deref()
            .or_else(|| class_req.as_ref().and_then(|r| r.arch.as_deref()));

        // If both filter.arch and class_req.arch are set and disagree, nothing can match.
        if let (Some(a), Some(Some(b))) = (
            filter.arch.as_deref(),
            class_req.as_ref().map(|r| r.arch.as_deref()),
        ) && a != b
        {
            return Vec::new();
        }

        let required_perf = match (
            filter.min_cpu_perf,
            class_req.as_ref().map(|r| r.min_cpu_perf_score),
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let required_caps =
            filter.cpu_caps | class_req.as_ref().map_or(0, |r| r.required_cpu_caps_mask);

        self.entries
            .values()
            .filter(|entry| {
                if let Some(arch) = required_arch
                    && entry.profile.arch != arch
                {
                    return false;
                }
                if let Some(provider) = filter.provider
                    && entry.provider != provider
                {
                    return false;
                }
                if let Some(min_perf) = required_perf
                    && entry.profile.cpu_perf_score < min_perf
                {
                    return false;
                }
                if (entry.cpu_caps_mask & required_caps) != required_caps {
                    return false;
                }
                if let Some(gpu_kind) = &filter.gpu_kind
                    && entry.profile.gpu_kind.as_deref() != Some(gpu_kind.as_str())
                {
                    return false;
                }
                if let Some(min_gpu) = filter.min_gpu_count
                    && entry.profile.gpu_count < min_gpu
                {
                    return false;
                }
                !(filter.sensitive && !entry.sensitive_pool_eligible)
            })
            .collect()
    }
}

fn validate_entry(entry: &MachineCatalogEntry) -> Result<(), RegistryError> {
    let mt = entry.profile.machine_type.as_str();
    let err = |reason| RegistryError::InvalidEntry {
        machine_type: mt.to_owned(),
        reason,
    };

    if mt.is_empty() {
        return Err(err("machine_type must not be empty"));
    }
    if entry.profile.arch != ARCH_X86_64 && entry.profile.arch != ARCH_AARCH64 {
        return Err(err("arch must be 'x86_64' or 'aarch64'"));
    }
    if entry.profile.cpu_millis < 1000 || !entry.profile.cpu_millis.is_multiple_of(1000) {
        return Err(err("cpu_millis must be a positive multiple of 1000"));
    }
    if entry.profile.ram_mib == 0 {
        return Err(err("ram_mib must be greater than zero"));
    }
    if entry.profile.disk_mib == 0 {
        return Err(err("disk_mib must be greater than zero"));
    }
    if !entry.profile.cpu_perf_score.is_finite() || entry.profile.cpu_perf_score <= 0.0 {
        return Err(err("cpu_perf_score must be finite and positive"));
    }
    if entry.profile.numa_nodes == 0 {
        return Err(err("numa_nodes must be at least 1"));
    }
    if entry.numa_topology.nodes != entry.profile.numa_nodes {
        return Err(err("numa_topology.nodes must match profile.numa_nodes"));
    }
    if entry.numa_topology.cores_per_node == 0 || entry.numa_topology.ram_mib_per_node == 0 {
        return Err(err("numa_topology per-node cores and RAM must be positive"));
    }
    if entry.chiplet_count == 0 {
        return Err(err("chiplet_count must be at least 1"));
    }
    if entry.cpu_class.trim().is_empty() {
        return Err(err("cpu_class must not be empty"));
    }
    match (&entry.profile.gpu_kind, entry.profile.gpu_count) {
        (Some(kind), count) if kind.is_empty() || count == 0 => {
            return Err(err("gpu_kind requires non-empty name and gpu_count > 0"));
        }
        (None, count) if count > 0 => {
            return Err(err("gpu_count > 0 requires gpu_kind"));
        }
        _ => {}
    }

    Ok(())
}

fn update_len_prefixed_str(hasher: &mut Sha256, s: &str) {
    let bytes = s.as_bytes();
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn compute_registry_digest(entries: &BTreeMap<String, MachineCatalogEntry>) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"rvisor-infra-ami/machine-registry/v1\0");
    hasher.update((entries.len() as u64).to_le_bytes());

    for entry in entries.values() {
        let p = &entry.profile;
        update_len_prefixed_str(&mut hasher, &p.machine_type);
        update_len_prefixed_str(&mut hasher, &p.arch);
        hasher.update(p.cpu_millis.to_le_bytes());
        hasher.update(p.ram_mib.to_le_bytes());
        hasher.update(p.disk_mib.to_le_bytes());
        hasher.update(p.cpu_perf_score.to_bits().to_le_bytes());
        hasher.update(p.numa_nodes.to_le_bytes());
        match &p.gpu_kind {
            Some(kind) => {
                hasher.update([1u8]);
                update_len_prefixed_str(&mut hasher, kind);
            }
            None => hasher.update([0u8]),
        }
        hasher.update(p.gpu_count.to_le_bytes());

        update_len_prefixed_str(&mut hasher, entry.provider.as_str());
        update_len_prefixed_str(&mut hasher, &entry.cpu_class);
        hasher.update(entry.cpu_caps_mask.to_le_bytes());
        hasher.update(entry.numa_topology.nodes.to_le_bytes());
        hasher.update(entry.numa_topology.cores_per_node.to_le_bytes());
        hasher.update(entry.numa_topology.ram_mib_per_node.to_le_bytes());
        hasher.update(entry.numa_topology.chiplets_per_node.to_le_bytes());
        hasher.update(entry.chiplet_count.to_le_bytes());
        hasher.update([u8::from(entry.sensitive_pool_eligible)]);
        hasher.update(entry.hourly_on_demand_millicents.to_le_bytes());
        hasher.update(entry.hourly_spot_millicents.to_le_bytes());
    }

    hasher.finalize().into()
}
