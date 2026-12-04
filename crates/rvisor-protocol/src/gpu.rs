use crate::WireError;

/// A zero-padded, lowercase GPU model selector from a job create record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuKind(pub(crate) [u8; 16]);

impl GpuKind {
    pub const ANY: Self = Self([0; 16]);

    pub fn new(kind: &str) -> Result<Self, WireError> {
        if kind.is_empty() || kind.len() > 16 || !kind.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(WireError::InvalidField(
                "gpu.kind must contain 1 to 16 ASCII graphic bytes",
            ));
        }
        let mut bytes = [0; 16];
        bytes[..kind.len()].copy_from_slice(kind.as_bytes());
        bytes.make_ascii_lowercase();
        Ok(Self(bytes))
    }

    pub fn as_str(&self) -> &str {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(16);
        std::str::from_utf8(&self.0[..end]).expect("validated ASCII GPU kind")
    }

    pub fn matches(&self, model: &str) -> bool {
        *self == Self::ANY || gpu_model_matches(model, self.as_str())
    }

    pub(crate) fn validate(self, count: u16) -> Result<(), WireError> {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(16);
        if (end > 0 && count == 0)
            || self.0[end..].iter().any(|&b| b != 0)
            || !self.0[..end]
                .iter()
                .all(|b| b.is_ascii_graphic() && !b.is_ascii_uppercase())
        {
            return Err(WireError::InvalidField("gpu.kind"));
        }
        Ok(())
    }
}

/// Token-based case-insensitive GPU model matcher.
///
/// Splits both `advertised_model` and `requested_kind` on non-alphanumeric separators
/// (`' '`, `'-'`, `'_'`, `'/'`, etc.) and checks that every requested token appears as an
/// exact token in `advertised_model`. This matches `"H100"` or `"H100-80GB"` against
/// `"NVIDIA H100 80GB HBM3"` while preventing false positives such as `"A10"` matching
/// `"NVIDIA A100-SXM4-80GB"` or `"L4"` matching `"NVIDIA L40S"`.
pub fn gpu_model_matches(advertised_model: &str, requested_kind: &str) -> bool {
    let req_tokens: Vec<String> = split_model_tokens(requested_kind);
    if req_tokens.is_empty() {
        return false;
    }
    let adv_tokens: Vec<String> = split_model_tokens(advertised_model);
    if adv_tokens.is_empty() {
        return false;
    }
    req_tokens
        .iter()
        .all(|rt| adv_tokens.iter().any(|at| at == rt))
}

fn split_model_tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

/// Highest GPU-to-GPU interconnect tier available on a worker host, ordered worst-to-best.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(u8)]
pub enum GpuInterconnectTier {
    /// Host exposes no assignable GPUs.
    #[default]
    None = 0,
    /// GPUs communicate over host PCIe / NUMA links only (no active NVLink P2P).
    Pcie = 1,
    /// Direct point-to-point NVLink islands connecting subsets of GPUs on the host.
    NvLink = 2,
    /// All assignable GPUs on the host form one all-to-all NVSwitch / NVLink domain.
    NvSwitch = 3,
    /// Multi-node NVLink fabric domain (e.g. NVSwitch fabric / NVL72 clique).
    NvLinkFabric = 4,
}

impl GpuInterconnectTier {
    /// Canonical lowercase wire/API string.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pcie => "pcie",
            Self::NvLink => "nvlink",
            Self::NvSwitch => "nvswitch",
            Self::NvLinkFabric => "nvlink_fabric",
        }
    }

    /// Decode from a wire discriminant byte.
    pub const fn from_u8(raw: u8) -> Result<Self, WireError> {
        match raw {
            0 => Ok(Self::None),
            1 => Ok(Self::Pcie),
            2 => Ok(Self::NvLink),
            3 => Ok(Self::NvSwitch),
            4 => Ok(Self::NvLinkFabric),
            _ => Err(WireError::InvalidDiscriminant {
                field: "gpu_topology.interconnect_tier",
                value: raw as u64,
            }),
        }
    }

    /// Parse from canonical lowercase wire/API string.
    pub fn parse(s: &str) -> Result<Self, WireError> {
        match s {
            "none" => Ok(Self::None),
            "pcie" => Ok(Self::Pcie),
            "nvlink" => Ok(Self::NvLink),
            "nvswitch" => Ok(Self::NvSwitch),
            "nvlink_fabric" => Ok(Self::NvLinkFabric),
            _ => Err(WireError::InvalidField("gpu_topology.interconnect_tier")),
        }
    }
}

/// Fixed-layout, host-agnostic GPU topology summary advertised by GPU workers for gang
/// scheduling and locality-aware placement (`#2901`).
///
/// Contains zero host-identifying strings or raw PCI/UUID values; multi-node NVLink fabric
/// membership is carried as an opaque 64-bit SHA-256 domain fingerprint (`fabric_domain_hash`).
///
/// Binary wire layout (`18` bytes, little-endian):
/// - `0`:      `interconnect_tier: u8` ([`GpuInterconnectTier`])
/// - `1`:      `flags: u8` (bit `0` = [`Self::FLAG_HAS_FABRIC_DOMAIN`]; bits `1..8` must be `0`)
/// - `2..4`:   `numa_node_count: u16`
/// - `4..6`:   `nvlink_island_count: u16`
/// - `6..8`:   `max_nvlink_island_size: u16`
/// - `8..10`:  `min_nvlink_links_per_gpu: u16`
/// - `10..18`: `fabric_domain_hash: u64` (`0` when [`Self::FLAG_HAS_FABRIC_DOMAIN`] is unset)
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct GpuTopologySummary {
    pub interconnect_tier: GpuInterconnectTier,
    pub flags: u8,
    /// Number of distinct host NUMA nodes hosting assignable GPUs (`0` if unknown or no GPUs).
    pub numa_node_count: u16,
    /// Number of NVLink-connected peer islands (size >= 2) among assignable GPUs.
    pub nvlink_island_count: u16,
    /// Size (in GPUs) of the largest single NVLink-connected island on the host.
    pub max_nvlink_island_size: u16,
    /// Minimum active NVLink count across NVLink-connected GPUs (`0` when no active NVLinks).
    pub min_nvlink_links_per_gpu: u16,
    /// Opaque 64-bit fingerprint of `(fabric_cluster_uuid, fabric_clique_id)` when all
    /// assignable GPUs belong to one active multi-node NVLink fabric domain; `0` otherwise.
    pub fabric_domain_hash: u64,
}

impl GpuTopologySummary {
    pub const WIRE_LEN: usize = 18;
    pub const FLAG_HAS_FABRIC_DOMAIN: u8 = 1 << 0;
    const VALID_FLAGS: u8 = Self::FLAG_HAS_FABRIC_DOMAIN;

    /// Returns `true` when this worker advertises an active multi-node NVLink fabric domain.
    #[inline]
    pub const fn has_fabric_domain(self) -> bool {
        (self.flags & Self::FLAG_HAS_FABRIC_DOMAIN) != 0 && self.fabric_domain_hash != 0
    }

    /// Validates internal consistency of all fields and flag bits.
    pub const fn validate(self) -> Result<(), WireError> {
        if (self.flags & !Self::VALID_FLAGS) != 0 {
            return Err(WireError::InvalidField("gpu_topology.flags"));
        }
        let has_flag = (self.flags & Self::FLAG_HAS_FABRIC_DOMAIN) != 0;
        if has_flag != (self.fabric_domain_hash != 0) {
            return Err(WireError::InvalidField("gpu_topology.fabric_domain_hash"));
        }
        if matches!(
            self.interconnect_tier,
            GpuInterconnectTier::None | GpuInterconnectTier::Pcie
        ) && (self.nvlink_island_count != 0
            || self.max_nvlink_island_size != 0
            || self.min_nvlink_links_per_gpu != 0)
        {
            return Err(WireError::InvalidField("gpu_topology.nvlink_fields"));
        }
        if matches!(
            self.interconnect_tier,
            GpuInterconnectTier::NvLink
                | GpuInterconnectTier::NvSwitch
                | GpuInterconnectTier::NvLinkFabric
        ) && (self.nvlink_island_count == 0 || self.max_nvlink_island_size < 2)
        {
            return Err(WireError::InvalidField("gpu_topology.nvlink_island_size"));
        }
        if matches!(self.interconnect_tier, GpuInterconnectTier::NvLinkFabric) != has_flag {
            return Err(WireError::InvalidField("gpu_topology.fabric_domain_hash"));
        }
        Ok(())
    }

    /// Encode to fixed 18-byte little-endian wire representation.
    pub fn encode(self) -> Result<[u8; Self::WIRE_LEN], WireError> {
        self.validate()?;
        let mut out = [0u8; Self::WIRE_LEN];
        out[0] = self.interconnect_tier as u8;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.numa_node_count.to_le_bytes());
        out[4..6].copy_from_slice(&self.nvlink_island_count.to_le_bytes());
        out[6..8].copy_from_slice(&self.max_nvlink_island_size.to_le_bytes());
        out[8..10].copy_from_slice(&self.min_nvlink_links_per_gpu.to_le_bytes());
        out[10..18].copy_from_slice(&self.fabric_domain_hash.to_le_bytes());
        Ok(out)
    }

    /// Decode from the leading [`Self::WIRE_LEN`] (18) little-endian bytes of `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let summary = Self {
            interconnect_tier: GpuInterconnectTier::from_u8(bytes[0])?,
            flags: bytes[1],
            numa_node_count: u16::from_le_bytes([bytes[2], bytes[3]]),
            nvlink_island_count: u16::from_le_bytes([bytes[4], bytes[5]]),
            max_nvlink_island_size: u16::from_le_bytes([bytes[6], bytes[7]]),
            min_nvlink_links_per_gpu: u16::from_le_bytes([bytes[8], bytes[9]]),
            fabric_domain_hash: u64::from_le_bytes(bytes[10..18].try_into().unwrap()),
        };
        summary.validate()?;
        Ok(summary)
    }
}

/// GPU topology & locality affinity requirements for multi-GPU sandboxes and `JobGroup`
/// gang scheduling (`#2901`).
///
/// Binary wire layout (`4` bytes, little-endian):
/// - `0`: `min_interconnect: u8` ([`GpuInterconnectTier`])
/// - `1`: `flags: u8` (bit 0 = same AZ, bit 1 = same NVLink fabric, bit 2 = single NVLink island)
/// - `2..4`: `min_nvlink_links_per_gpu: u16`
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct GpuAffinitySpec {
    /// Minimum intra-host GPU interconnect tier required on every placed worker.
    pub min_interconnect: GpuInterconnectTier,
    /// Require all gang members to be placed in the same availability zone (`same_az`).
    pub require_same_az: bool,
    /// Require all gang members to share one active multi-node NVLink fabric domain.
    pub require_same_nvlink_fabric: bool,
    /// Require all GPUs allocated to a single gang member on one worker to fit inside one
    /// NVLink island (`topology.max_nvlink_island_size >= gpus_per_worker`).
    pub require_single_nvlink_island: bool,
    /// Minimum active NVLink count per GPU (`0` = unconstrained).
    pub min_nvlink_links_per_gpu: u16,
}

impl GpuAffinitySpec {
    pub const WIRE_LEN: usize = 4;
    const FLAG_SAME_AZ: u8 = 1 << 0;
    const FLAG_SAME_NVLINK_FABRIC: u8 = 1 << 1;
    const FLAG_SINGLE_NVLINK_ISLAND: u8 = 1 << 2;
    const VALID_FLAGS: u8 =
        Self::FLAG_SAME_AZ | Self::FLAG_SAME_NVLINK_FABRIC | Self::FLAG_SINGLE_NVLINK_ISLAND;

    /// Validates that flags and interconnect floor are internally consistent.
    pub const fn validate(self) -> Result<(), WireError> {
        if self.require_same_nvlink_fabric
            && matches!(self.min_interconnect, GpuInterconnectTier::None)
        {
            return Err(WireError::InvalidField("gpu_affinity.min_interconnect"));
        }
        Ok(())
    }

    /// Returns `true` if a single worker advertising `topology` satisfies this spec for a
    /// job/member requesting `gpus_per_worker` GPUs.
    pub const fn matches_worker(self, topology: &GpuTopologySummary, gpus_per_worker: u16) -> bool {
        if (topology.interconnect_tier as u8) < (self.min_interconnect as u8) {
            return false;
        }
        if self.min_nvlink_links_per_gpu > 0
            && topology.min_nvlink_links_per_gpu < self.min_nvlink_links_per_gpu
        {
            return false;
        }
        if self.require_same_nvlink_fabric && !topology.has_fabric_domain() {
            return false;
        }
        if self.require_single_nvlink_island
            && gpus_per_worker > 1
            && topology.max_nvlink_island_size < gpus_per_worker
        {
            return false;
        }
        true
    }

    /// Returns `true` if two gang-candidate workers `(a, b)` are mutually compatible under
    /// cross-worker locality constraints (`same_az` and `same_nvlink_fabric`).
    pub const fn compatible_pair(
        self,
        a: &GpuTopologySummary,
        b: &GpuTopologySummary,
        same_az: bool,
    ) -> bool {
        if self.require_same_az && !same_az {
            return false;
        }
        if self.require_same_nvlink_fabric {
            if !a.has_fabric_domain() || !b.has_fabric_domain() {
                return false;
            }
            if a.fabric_domain_hash != b.fabric_domain_hash {
                return false;
            }
        }
        true
    }

    /// Encode to fixed 4-byte little-endian wire representation.
    pub fn encode(self) -> Result<[u8; Self::WIRE_LEN], WireError> {
        self.validate()?;
        let mut flags = 0u8;
        if self.require_same_az {
            flags |= Self::FLAG_SAME_AZ;
        }
        if self.require_same_nvlink_fabric {
            flags |= Self::FLAG_SAME_NVLINK_FABRIC;
        }
        if self.require_single_nvlink_island {
            flags |= Self::FLAG_SINGLE_NVLINK_ISLAND;
        }
        let mut out = [0u8; Self::WIRE_LEN];
        out[0] = self.min_interconnect as u8;
        out[1] = flags;
        out[2..4].copy_from_slice(&self.min_nvlink_links_per_gpu.to_le_bytes());
        Ok(out)
    }

    /// Decode from the leading [`Self::WIRE_LEN`] (4) little-endian bytes of `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let min_interconnect = GpuInterconnectTier::from_u8(bytes[0])?;
        let flags = bytes[1];
        if (flags & !Self::VALID_FLAGS) != 0 {
            return Err(WireError::InvalidField("gpu_affinity.flags"));
        }
        let spec = Self {
            min_interconnect,
            require_same_az: (flags & Self::FLAG_SAME_AZ) != 0,
            require_same_nvlink_fabric: (flags & Self::FLAG_SAME_NVLINK_FABRIC) != 0,
            require_single_nvlink_island: (flags & Self::FLAG_SINGLE_NVLINK_ISLAND) != 0,
            min_nvlink_links_per_gpu: u16::from_le_bytes([bytes[2], bytes[3]]),
        };
        spec.validate()?;
        Ok(spec)
    }
}

#[cfg(test)]
#[path = "gpu_test.rs"]
mod tests;
