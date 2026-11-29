//! Generated NVIDIA Open Kernel Module ABI tables, versioned parameter structs,
//! capability segmentation, and fast ioctl/RM/UVM dispatch.
//!
//! All struct layouts (`sizeof`, `alignof`, `offsetof`) and command numbers are
//! extracted directly from tagged releases of `NVIDIA/open-gpu-kernel-modules`
//! (`550.54.15` through `620.70.10`) using `clang` via
//! `crates/rvisor-warden-gpu/tools/extract_nvidia_abi.py`.

pub mod constants;
pub mod structs;
pub mod types;
pub mod versions;

pub use types::{
    AbiError, ClassId, DriverCapabilities, DriverSupportStatus, DriverVersion, HandlerKind,
    IoctlKind, IoctlSpec, MAX_IOCTL_PAYLOAD_SIZE, NvHandle, NvP64, NvUuid, RmAllocSpec,
    RmControlSpec, UvmIoctlSpec,
};
pub use versions::{AbiProfile, VersionNode};

/// Resolved NVIDIA kernel driver ABI handle for a specific `DriverVersion`.
///
/// Zero-allocation, `Copy` handle holding a `'static` reference to compact
/// compile-time `.rodata` open-addressed index tables and sorted spec slices.
/// See `crates/rvisor-warden-gpu/ABI_BENCHMARKS.md` for measured lookup latency
/// and memory footprint comparisons against generated `match`, sorted binary
/// search, and `HashMap`.
#[derive(Debug, Clone, Copy)]
pub struct DriverAbi {
    version: DriverVersion,
    parent: Option<DriverVersion>,
    status: DriverSupportStatus,
    profile: AbiProfile,
    tables: &'static versions::ProfileTables,
}

impl PartialEq for DriverAbi {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.parent == other.parent
            && self.status == other.status
            && self.profile == other.profile
    }
}

impl Eq for DriverAbi {}

impl DriverAbi {
    /// Resolves the ABI table for `version`.
    ///
    /// - `DriverSupportStatus::Supported` versions always succeed.
    /// - `DriverSupportStatus::Unqualified` versions succeed only when
    ///   `allow_unqualified` is `true`, otherwise returning [`AbiError::UnqualifiedDriver`].
    /// - `DriverSupportStatus::Unknown` versions always return
    ///   [`AbiError::UnsupportedDriver`].
    pub fn for_version(version: DriverVersion, allow_unqualified: bool) -> Result<Self, AbiError> {
        let Some(node) = find_version_node(version) else {
            return Err(AbiError::UnsupportedDriver(version));
        };
        if node.status == DriverSupportStatus::Unqualified && !allow_unqualified {
            return Err(AbiError::UnqualifiedDriver(version));
        }
        Ok(Self {
            version: node.version,
            parent: node.parent,
            status: node.status,
            profile: node.profile,
            tables: versions::profile_tables(node.profile),
        })
    }

    /// Returns the qualification status of `version` in the sparse version tree.
    pub fn support_status(version: DriverVersion) -> DriverSupportStatus {
        match find_version_node(version) {
            Some(node) => node.status,
            None => DriverSupportStatus::Unknown,
        }
    }

    /// Returns the immediate parent version of `version` in the sparse inheritance tree.
    pub fn parent_version_of(version: DriverVersion) -> Option<DriverVersion> {
        find_version_node(version).and_then(|node| node.parent)
    }

    /// Returns the ancestry chain from `version` up to the root baseline version,
    /// or `None` if `version` is unknown.
    pub fn version_ancestry(version: DriverVersion) -> Option<Vec<DriverVersion>> {
        let mut node = find_version_node(version)?;
        let mut chain = vec![node.version];
        while let Some(parent) = node.parent {
            chain.push(parent);
            node = find_version_node(parent)?;
        }
        Some(chain)
    }

    /// Returns all explicitly qualified (`Supported`) driver versions.
    pub const fn supported_versions() -> &'static [DriverVersion] {
        versions::SUPPORTED_VERSIONS
    }

    /// Returns all nodes in the sparse driver version inheritance tree.
    pub const fn version_nodes() -> &'static [VersionNode] {
        versions::VERSION_NODES
    }

    /// Returns the command name if `cmd` is an explicitly denied unbounded debug control.
    pub fn is_unbounded_debug_control(cmd: u32) -> Option<&'static str> {
        for &(denied_cmd, name) in constants::DENIED_UNBOUNDED_DEBUG_CONTROLS {
            if denied_cmd == cmd {
                return Some(name);
            }
        }
        None
    }

    /// Resolved driver version.
    pub const fn version(&self) -> DriverVersion {
        self.version
    }

    /// Immediate parent version in the sparse inheritance tree, if any.
    pub const fn parent_version(&self) -> Option<DriverVersion> {
        self.parent
    }

    /// Qualification status of this resolved version.
    pub const fn status(&self) -> DriverSupportStatus {
        self.status
    }

    /// Underlying extracted ABI profile backing this resolved version.
    pub const fn profile(&self) -> AbiProfile {
        self.profile
    }

    /// Looks up a frontend `/dev/nvidia*` ioctl escape spec by `IOC_NR(cmd)`.
    #[inline]
    pub const fn frontend_ioctl(&self, nr: u32) -> Option<&'static IoctlSpec> {
        self.tables.frontend_idx.lookup(self.tables.frontend, nr)
    }

    /// Looks up an RM control spec by `NVOS54_PARAMETERS.cmd`.
    #[inline]
    pub const fn rm_control(&self, cmd: u32) -> Option<&'static RmControlSpec> {
        self.tables
            .rm_control_idx
            .lookup(self.tables.rm_control, cmd)
    }

    /// Looks up an RM allocation class spec by `ClassId`.
    #[inline]
    pub const fn rm_alloc(&self, class_id: ClassId) -> Option<&'static RmAllocSpec> {
        self.tables
            .rm_alloc_idx
            .lookup(self.tables.rm_alloc, class_id.raw())
    }

    /// Looks up a `/dev/nvidia-uvm` ioctl spec by command number.
    #[inline]
    pub const fn uvm_ioctl(&self, cmd: u32) -> Option<&'static UvmIoctlSpec> {
        self.tables.uvm_idx.lookup(self.tables.uvm, cmd)
    }

    /// Validates a frontend ioctl escape against allowlist, capability set, and payload cap.
    #[inline]
    pub fn check_frontend_ioctl(
        &self,
        nr: u32,
        enabled_caps: DriverCapabilities,
        payload_size: u32,
    ) -> Result<&'static IoctlSpec, AbiError> {
        let spec = self
            .frontend_ioctl(nr)
            .ok_or(AbiError::UnknownCommand(nr))?;
        if !spec.is_allowed(enabled_caps) {
            return Err(AbiError::CapabilityDenied {
                name: spec.name,
                required: spec.required_caps,
                enabled: enabled_caps,
            });
        }
        let cap = spec.max_payload.min(MAX_IOCTL_PAYLOAD_SIZE);
        if payload_size > cap {
            return Err(AbiError::PayloadTooLarge {
                name: spec.name,
                size: payload_size,
                max: cap,
            });
        }
        Ok(spec)
    }

    /// Validates an RM control command against the unbounded-debug denylist, allowlist,
    /// capability set, and payload cap (<= 1 MiB).
    #[inline]
    pub fn check_rm_control(
        &self,
        cmd: u32,
        enabled_caps: DriverCapabilities,
        payload_size: u32,
    ) -> Result<&'static RmControlSpec, AbiError> {
        if let Some(name) = Self::is_unbounded_debug_control(cmd) {
            return Err(AbiError::UnboundedControlDenied { cmd, name });
        }
        let spec = self.rm_control(cmd).ok_or(AbiError::UnknownCommand(cmd))?;
        if !spec.is_allowed(enabled_caps) {
            return Err(AbiError::CapabilityDenied {
                name: spec.name,
                required: spec.required_caps,
                enabled: enabled_caps,
            });
        }
        let cap = spec.max_payload.min(MAX_IOCTL_PAYLOAD_SIZE);
        if payload_size > cap {
            return Err(AbiError::PayloadTooLarge {
                name: spec.name,
                size: payload_size,
                max: cap,
            });
        }
        Ok(spec)
    }

    /// Validates an RM allocation class against allowlist, capability set, and payload cap.
    #[inline]
    pub fn check_rm_alloc(
        &self,
        class_id: ClassId,
        enabled_caps: DriverCapabilities,
        payload_size: u32,
    ) -> Result<&'static RmAllocSpec, AbiError> {
        let spec = self
            .rm_alloc(class_id)
            .ok_or(AbiError::UnknownCommand(class_id.raw()))?;
        if !spec.is_allowed(enabled_caps) {
            return Err(AbiError::CapabilityDenied {
                name: spec.name,
                required: spec.required_caps,
                enabled: enabled_caps,
            });
        }
        let cap = spec.max_payload.min(MAX_IOCTL_PAYLOAD_SIZE);
        if payload_size > cap {
            return Err(AbiError::PayloadTooLarge {
                name: spec.name,
                size: payload_size,
                max: cap,
            });
        }
        Ok(spec)
    }

    /// Validates a UVM ioctl against allowlist, capability set, and payload cap.
    #[inline]
    pub fn check_uvm_ioctl(
        &self,
        cmd: u32,
        enabled_caps: DriverCapabilities,
        payload_size: u32,
    ) -> Result<&'static UvmIoctlSpec, AbiError> {
        let spec = self.uvm_ioctl(cmd).ok_or(AbiError::UnknownCommand(cmd))?;
        if !spec.is_allowed(enabled_caps) {
            return Err(AbiError::CapabilityDenied {
                name: spec.name,
                required: spec.required_caps,
                enabled: enabled_caps,
            });
        }
        let cap = spec.max_payload.min(MAX_IOCTL_PAYLOAD_SIZE);
        if payload_size > cap {
            return Err(AbiError::PayloadTooLarge {
                name: spec.name,
                size: payload_size,
                max: cap,
            });
        }
        Ok(spec)
    }

    /// Returns all sorted frontend ioctl specs for this driver version.
    pub const fn all_frontend_ioctls(&self) -> &'static [IoctlSpec] {
        self.tables.frontend
    }

    /// Returns all sorted RM control specs for this driver version.
    pub const fn all_rm_controls(&self) -> &'static [RmControlSpec] {
        self.tables.rm_control
    }

    /// Returns all sorted RM allocation specs for this driver version.
    pub const fn all_rm_allocs(&self) -> &'static [RmAllocSpec] {
        self.tables.rm_alloc
    }

    /// Returns all sorted UVM ioctl specs for this driver version.
    pub const fn all_uvm_ioctls(&self) -> &'static [UvmIoctlSpec] {
        self.tables.uvm
    }

    /// Returns the static `.rodata` index table size (bytes) for this profile.
    pub const fn static_index_bytes(&self) -> usize {
        (self.tables.frontend_idx.slots.len()
            + self.tables.rm_alloc_idx.slots.len()
            + self.tables.rm_control_idx.slots.len()
            + self.tables.uvm_idx.slots.len())
            * core::mem::size_of::<(u32, u16)>()
    }
}

fn find_version_node(version: DriverVersion) -> Option<&'static VersionNode> {
    versions::VERSION_NODES
        .iter()
        .find(|n| n.version == version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_version_parse_and_display() {
        let v = DriverVersion::parse("570.133.07").unwrap();
        assert_eq!(v, DriverVersion::new(570, 133, 7));
        assert_eq!(v.to_string(), "570.133.07");

        let v2 = DriverVersion::parse("550.54").unwrap();
        assert_eq!(v2, DriverVersion::new(550, 54, 0));

        assert!(DriverVersion::parse("550").is_err());
        assert!(DriverVersion::parse("550.54.15.1").is_err());
        assert!(DriverVersion::parse("abc.1.2").is_err());
    }

    #[test]
    fn capability_bitops_and_display() {
        let caps = DriverCapabilities::COMPUTE | DriverCapabilities::UTILITY;
        assert_eq!(caps, DriverCapabilities::DEFAULT);
        assert!(caps.contains(DriverCapabilities::COMPUTE));
        assert!(!caps.contains(DriverCapabilities::GRAPHICS));
        assert_eq!(caps.to_string(), "compute,utility");
        assert_eq!(DriverCapabilities::NONE.to_string(), "none");
        assert!(DriverCapabilities::from_bits(caps.bits()) == Some(caps));
        assert!(DriverCapabilities::from_bits(1 << 31).is_none());
    }
}
