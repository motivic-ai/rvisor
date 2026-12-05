//! `JobGroup` gang-scheduling contract types, binary wire encoding, and deterministic
//! rendezvous environment helpers (`#2901`).

use crate::WireError;
use crate::gpu::GpuAffinitySpec;
use crate::ids::ProjectId;
use crate::records::MESH_ID_BIT;

/// Current binary encoding version for [`JobGroupSpec`].
pub const JOB_GROUP_SPEC_VERSION: u8 = 1;

/// Maximum supported `world_size` (members) in a single `JobGroup`.
pub const MAX_GROUP_WORLD_SIZE: u16 = 256;

/// Maximum length of a DNS-label-safe `JobGroupSpec::name`.
pub const MAX_GROUP_NAME_LEN: usize = 63;

/// Default PyTorch / NCCL / rendezvous master port (`29500`).
pub const DEFAULT_GROUP_MASTER_PORT: u16 = 29_500;

/// Mesh DNS suffix used to construct `RVISOR_MASTER_ADDR`.
pub const GROUP_MESH_DNS_SUFFIX: &str = "mesh.rvisor.internal";

const FLAG_ANTI_AFFINITY_HOST: u8 = 1 << 0;
const VALID_FLAGS: u8 = FLAG_ANTI_AFFINITY_HOST;
const FIXED_HEADER_LEN: usize = 38;

/// Placement atomicity mode for a `JobGroup`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum GroupPlacementMode {
    /// Each member job is placed independently as capacity becomes available.
    #[default]
    Independent = 0,
    /// Atomic all-or-nothing placement of all `world_size` linked jobs together.
    Gang = 1,
}

impl GroupPlacementMode {
    /// Canonical lowercase wire/API string.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Independent => "independent",
            Self::Gang => "gang",
        }
    }

    /// Decode from a 1-byte wire discriminant.
    pub const fn from_u8(raw: u8) -> Result<Self, WireError> {
        match raw {
            0 => Ok(Self::Independent),
            1 => Ok(Self::Gang),
            _ => Err(WireError::InvalidDiscriminant {
                field: "job_group.placement",
                value: raw as u64,
            }),
        }
    }

    /// Parse from canonical lowercase wire/API string.
    pub fn parse(s: &str) -> Result<Self, WireError> {
        match s {
            "independent" => Ok(Self::Independent),
            "gang" => Ok(Self::Gang),
            _ => Err(WireError::InvalidField("job_group.placement")),
        }
    }
}

/// Topology / locality constraint for placing members of a `JobGroup`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum GroupLocality {
    /// No locality constraint across members.
    #[default]
    None = 0,
    /// Co-locate all `N` members on one physical worker (pod / mini-cluster with zero-hop
    /// in-memory `rvisor-worker-switch` rings).
    SameHost = 1,
    /// Place all `N` members inside one availability zone (paired with `anti_affinity_host`
    /// for distributed multi-node GPU training/inference across `N` distinct workers in one AZ).
    SameAz = 2,
    /// High-availability anti-affinity spreading members across distinct workers and distinct
    /// AZs when available.
    Spread = 3,
}

impl GroupLocality {
    /// Canonical lowercase wire/API string.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SameHost => "same_host",
            Self::SameAz => "same_az",
            Self::Spread => "spread",
        }
    }

    /// Decode from a 1-byte wire discriminant.
    pub const fn from_u8(raw: u8) -> Result<Self, WireError> {
        match raw {
            0 => Ok(Self::None),
            1 => Ok(Self::SameHost),
            2 => Ok(Self::SameAz),
            3 => Ok(Self::Spread),
            _ => Err(WireError::InvalidDiscriminant {
                field: "job_group.locality",
                value: raw as u64,
            }),
        }
    }

    /// Parse from canonical lowercase wire/API string.
    pub fn parse(s: &str) -> Result<Self, WireError> {
        match s {
            "none" => Ok(Self::None),
            "same_host" => Ok(Self::SameHost),
            "same_az" => Ok(Self::SameAz),
            "spread" => Ok(Self::Spread),
            _ => Err(WireError::InvalidField("job_group.locality")),
        }
    }
}

/// Failure / preemption fate-sharing policy across members of a `JobGroup`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum GroupFateSharing {
    /// Member failure does not affect surviving peers.
    #[default]
    Independent = 0,
    /// Any member failure or preemption terminates all surviving peers in the group.
    TerminateGroup = 1,
    /// Any member failure or preemption checkpoints and restarts the gang together.
    CheckpointRestart = 2,
}

impl GroupFateSharing {
    /// Canonical lowercase wire/API string.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Independent => "independent",
            Self::TerminateGroup => "terminate_group",
            Self::CheckpointRestart => "checkpoint_restart",
        }
    }

    /// Decode from a 1-byte wire discriminant.
    pub const fn from_u8(raw: u8) -> Result<Self, WireError> {
        match raw {
            0 => Ok(Self::Independent),
            1 => Ok(Self::TerminateGroup),
            2 => Ok(Self::CheckpointRestart),
            _ => Err(WireError::InvalidDiscriminant {
                field: "job_group.fate_sharing",
                value: raw as u64,
            }),
        }
    }

    /// Parse from canonical lowercase wire/API string.
    pub fn parse(s: &str) -> Result<Self, WireError> {
        match s {
            "independent" => Ok(Self::Independent),
            "terminate_group" => Ok(Self::TerminateGroup),
            "checkpoint_restart" => Ok(Self::CheckpointRestart),
            _ => Err(WireError::InvalidField("job_group.fate_sharing")),
        }
    }
}

/// Returns `true` if `name` is a valid DNS-label-safe `JobGroup` name:
/// 1..=63 ASCII bytes in `[a-z0-9-]`, neither starting nor ending with `'-'`.
pub fn is_valid_group_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_GROUP_NAME_LEN {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Deterministic mesh identifier for a `JobGroup`, with [`MESH_ID_BIT`] (bit 63) always set.
#[inline]
pub const fn group_mesh_id(group_id: u64) -> u64 {
    MESH_ID_BIT | (group_id & !MESH_ID_BIT)
}

/// Deterministic DNS alias for a `JobGroup` member rank (`"rank-<rank>"`).
#[inline]
pub fn group_member_alias(rank: u16) -> String {
    format!("rank-{rank}")
}

/// Deterministic mesh DNS name of rank 0 (`"rank-0.<group_name>.mesh.rvisor.internal"`).
#[inline]
pub fn group_master_addr(group_name: &str) -> String {
    format!("rank-0.{group_name}.{GROUP_MESH_DNS_SUFFIX}")
}

/// Deterministic rendezvous environment variables injected into each `JobGroup` member (`#2901`).
pub fn group_rendezvous_env(
    group_id_str: &str,
    group_name: &str,
    rank: u16,
    world_size: u16,
    master_port: u16,
) -> Vec<(String, String)> {
    vec![
        ("RVISOR_GROUP_ID".to_owned(), group_id_str.to_owned()),
        ("RVISOR_RANK".to_owned(), rank.to_string()),
        ("RVISOR_WORLD_SIZE".to_owned(), world_size.to_string()),
        (
            "RVISOR_MASTER_ADDR".to_owned(),
            group_master_addr(group_name),
        ),
        ("RVISOR_MASTER_PORT".to_owned(), master_port.to_string()),
    ]
}

/// Specification of a `JobGroup` linking `world_size` co-scheduled jobs (`#2901`).
///
/// Publicly, `group_id` is formatted with `rvisor_common::id::ID_PREFIX_GROUP` (`"group-"`).
///
/// Binary wire layout (little-endian, versioned, zero compat shims):
/// - `0`:      `version: u8` ([`JOB_GROUP_SPEC_VERSION`])
/// - `1`:      `placement: u8` ([`GroupPlacementMode`])
/// - `2`:      `locality: u8` ([`GroupLocality`])
/// - `3`:      `fate_sharing: u8` ([`GroupFateSharing`])
/// - `4`:      `flags: u8` (bit 0 = `anti_affinity_host`; bits 1..8 must be 0)
/// - `5`:      `name_len: u8` (`1..=63`)
/// - `6..8`:   `world_size: u16`
/// - `8..10`:  `master_port: u16`
/// - `10..14`: `gpu_affinity: [u8; 4]` ([`GpuAffinitySpec`])
/// - `14..22`: `group_id: u64`
/// - `22..30`: `tenant_id: u64`
/// - `30..38`: `mesh_id: u64`
/// - `38..38 + name_len`: `name` UTF-8 bytes
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobGroupSpec {
    pub group_id: u64,
    pub name: String,
    pub tenant_id: ProjectId,
    pub world_size: u16,
    pub placement: GroupPlacementMode,
    pub locality: GroupLocality,
    pub anti_affinity_host: bool,
    pub fate_sharing: GroupFateSharing,
    pub gpu_affinity: GpuAffinitySpec,
    pub mesh_id: u64,
    pub master_port: u16,
}

impl JobGroupSpec {
    /// Construct a `JobGroupSpec` with standard defaults (`mesh_id = group_mesh_id(group_id)`,
    /// `master_port = DEFAULT_GROUP_MASTER_PORT`, `Gang` placement, `Independent` fate-sharing).
    pub fn new(
        group_id: u64,
        name: impl Into<String>,
        tenant_id: ProjectId,
        world_size: u16,
    ) -> Self {
        Self {
            group_id,
            name: name.into(),
            tenant_id,
            world_size,
            placement: GroupPlacementMode::Gang,
            locality: GroupLocality::None,
            anti_affinity_host: false,
            fate_sharing: GroupFateSharing::Independent,
            gpu_affinity: GpuAffinitySpec::default(),
            mesh_id: group_mesh_id(group_id),
            master_port: DEFAULT_GROUP_MASTER_PORT,
        }
    }

    /// Validate all fields and cross-field invariants.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.group_id == 0 {
            return Err(WireError::InvalidField("job_group.group_id"));
        }
        if !is_valid_group_name(&self.name) {
            return Err(WireError::InvalidField("job_group.name"));
        }
        if self.world_size == 0 || self.world_size > MAX_GROUP_WORLD_SIZE {
            return Err(WireError::InvalidField("job_group.world_size"));
        }
        if self.locality == GroupLocality::SameHost
            && self.anti_affinity_host
            && self.world_size > 1
        {
            return Err(WireError::InvalidField(
                "job_group.anti_affinity_host conflicts with same_host locality",
            ));
        }
        if self.master_port == 0 {
            return Err(WireError::InvalidField("job_group.master_port"));
        }
        if (self.mesh_id & MESH_ID_BIT) == 0 {
            return Err(WireError::InvalidField("job_group.mesh_id"));
        }
        self.gpu_affinity.validate()?;
        Ok(())
    }

    /// Encode to versioned little-endian binary wire representation.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        self.validate()?;
        let gpu_bytes = self.gpu_affinity.encode()?;
        let name_bytes = self.name.as_bytes();
        let mut flags = 0u8;
        if self.anti_affinity_host {
            flags |= FLAG_ANTI_AFFINITY_HOST;
        }

        let mut out = Vec::with_capacity(FIXED_HEADER_LEN + name_bytes.len());
        out.push(JOB_GROUP_SPEC_VERSION);
        out.push(self.placement as u8);
        out.push(self.locality as u8);
        out.push(self.fate_sharing as u8);
        out.push(flags);
        out.push(name_bytes.len() as u8);
        out.extend_from_slice(&self.world_size.to_le_bytes());
        out.extend_from_slice(&self.master_port.to_le_bytes());
        out.extend_from_slice(&gpu_bytes);
        out.extend_from_slice(&self.group_id.to_le_bytes());
        out.extend_from_slice(&self.tenant_id.to_le_bytes());
        out.extend_from_slice(&self.mesh_id.to_le_bytes());
        out.extend_from_slice(name_bytes);
        Ok(out)
    }

    /// Decode from versioned little-endian binary wire representation.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < FIXED_HEADER_LEN {
            return Err(WireError::BufferTooShort {
                expected: FIXED_HEADER_LEN,
                actual: bytes.len(),
            });
        }
        let version = bytes[0];
        if version != JOB_GROUP_SPEC_VERSION {
            return Err(WireError::UnsupportedVersion(u16::from(version)));
        }
        let placement = GroupPlacementMode::from_u8(bytes[1])?;
        let locality = GroupLocality::from_u8(bytes[2])?;
        let fate_sharing = GroupFateSharing::from_u8(bytes[3])?;
        let flags = bytes[4];
        if (flags & !VALID_FLAGS) != 0 {
            return Err(WireError::NonZeroReserved("job_group.flags"));
        }
        let name_len = usize::from(bytes[5]);
        let expected_len = FIXED_HEADER_LEN + name_len;
        if bytes.len() < expected_len {
            return Err(WireError::BufferTooShort {
                expected: expected_len,
                actual: bytes.len(),
            });
        }
        if bytes.len() > expected_len {
            return Err(WireError::TrailingBytes(bytes.len() - expected_len));
        }

        let world_size = u16::from_le_bytes([bytes[6], bytes[7]]);
        let master_port = u16::from_le_bytes([bytes[8], bytes[9]]);
        let gpu_affinity = GpuAffinitySpec::decode(&bytes[10..14])?;
        let group_id = u64::from_le_bytes(bytes[14..22].try_into().unwrap());
        let tenant_id = u64::from_le_bytes(bytes[22..30].try_into().unwrap());
        let mesh_id = u64::from_le_bytes(bytes[30..38].try_into().unwrap());
        let name = std::str::from_utf8(&bytes[38..expected_len])
            .map_err(|_| WireError::InvalidField("job_group.name"))?
            .to_owned();

        let spec = Self {
            group_id,
            name,
            tenant_id,
            world_size,
            placement,
            locality,
            anti_affinity_host: (flags & FLAG_ANTI_AFFINITY_HOST) != 0,
            fate_sharing,
            gpu_affinity,
            mesh_id,
            master_port,
        };
        spec.validate()?;
        Ok(spec)
    }
}

#[cfg(test)]
#[path = "group_test.rs"]
mod tests;
