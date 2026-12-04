//! Minimal self-contained NVIDIA open-gpu-kernel-modules ABI definitions for `native_gpu_probe`.
//!
//! Keeps `rvisor-warden-gpuio` free of any dev-dependency on `rvisor-warden-gpu` while preserving
//! the exact R550–R620 LP64 little-endian wire layouts, ioctl numbers, and version-tree profiles
//! exercised by the probe and its `--self-test`.

use core::fmt;
use core::mem::{align_of, offset_of, size_of};

pub mod constants {
    use super::ClassId;

    pub const NV_IOCTL_MAGIC: u32 = 70; // b'F'
    pub const NV_MAX_DEVICES: u32 = 0x20;

    pub const NV_ESC_RM_FREE: u32 = 0x29;
    pub const NV_ESC_RM_CONTROL: u32 = 0x2a;
    pub const NV_ESC_RM_ALLOC: u32 = 0x2b;
    pub const NV_ESC_RM_MAP_MEMORY: u32 = 0x4e;
    pub const NV_ESC_CARD_INFO: u32 = 0xc8;
    pub const NV_ESC_REGISTER_FD: u32 = 0xc9;

    pub const NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2: u32 = 0x13e;
    pub const NV0000_CTRL_CMD_SYSTEM_GET_FEATURES: u32 = 0x1f0;
    pub const NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2: u32 = 0x205;

    pub const NV01_MEMORY_SYSTEM: ClassId = ClassId::new(0x0000_003e);
    pub const NV01_MEMORY_LOCAL_USER: ClassId = ClassId::new(0x0000_0040);
    pub const NV01_ROOT_CLIENT: ClassId = ClassId::new(0x0000_0041);
    pub const NV01_DEVICE_0: ClassId = ClassId::new(0x0000_0080);
    pub const NV20_SUBDEVICE_0: ClassId = ClassId::new(0x0000_2080);

    pub const UVM_INITIALIZE: u32 = 0x3000_0001;
    pub const UVM_VALIDATE_VA_RANGE: u32 = 0x48;
    pub const UVM_MM_INITIALIZE: u32 = 0x4b;
    pub const UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE: u64 = 0x2;
}

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NvHandle(pub u32);

impl NvHandle {
    pub const NULL: Self = Self(0);
}

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NvP64(pub u64);

impl NvP64 {
    pub const NULL: Self = Self(0);
}

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassId(u32);

impl ClassId {
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DriverVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl DriverVersion {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        let mut parts = s.trim().split('.');
        let major_str = parts
            .next()
            .ok_or_else(|| format!("invalid NVIDIA driver version `{s}`"))?;
        let minor_str = parts
            .next()
            .ok_or_else(|| format!("invalid NVIDIA driver version `{s}`"))?;
        let patch_str = parts.next();
        if parts.next().is_some() {
            return Err(format!("invalid NVIDIA driver version `{s}`"));
        }
        let major = major_str
            .parse::<u32>()
            .map_err(|_| format!("invalid NVIDIA driver version `{s}`"))?;
        let minor = minor_str
            .parse::<u32>()
            .map_err(|_| format!("invalid NVIDIA driver version `{s}`"))?;
        let patch = match patch_str {
            Some(p) => p
                .parse::<u32>()
                .map_err(|_| format!("invalid NVIDIA driver version `{s}`"))?,
            None => 0,
        };
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for DriverVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}.{:02}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverSupportStatus {
    Supported,
    Unqualified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbiProfile {
    R550,
    R570,
    R580Dot178,
    R580,
    R595,
    R615,
    R620,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionNode {
    pub version: DriverVersion,
    pub status: DriverSupportStatus,
    pub profile: AbiProfile,
}

const VERSION_NODES: &[VersionNode] = &[
    VersionNode {
        version: DriverVersion::new(550, 54, 15),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R550,
    },
    VersionNode {
        version: DriverVersion::new(570, 133, 7),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R570,
    },
    VersionNode {
        version: DriverVersion::new(570, 172, 8),
        status: DriverSupportStatus::Unqualified,
        profile: AbiProfile::R570,
    },
    VersionNode {
        version: DriverVersion::new(580, 196, 11),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R580,
    },
    VersionNode {
        version: DriverVersion::new(580, 178, 4),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R580Dot178,
    },
    VersionNode {
        version: DriverVersion::new(595, 112, 13),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R595,
    },
    VersionNode {
        version: DriverVersion::new(615, 78, 8),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R615,
    },
    VersionNode {
        version: DriverVersion::new(615, 71, 9),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R615,
    },
    VersionNode {
        version: DriverVersion::new(620, 51, 0),
        status: DriverSupportStatus::Unqualified,
        profile: AbiProfile::R615,
    },
    VersionNode {
        version: DriverVersion::new(620, 70, 10),
        status: DriverSupportStatus::Supported,
        profile: AbiProfile::R620,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoctlKind {
    Simple { size: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RmControlSpec {
    name: &'static str,
    pub kind: IoctlKind,
}

impl RmControlSpec {
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverAbi {
    status: DriverSupportStatus,
    profile: AbiProfile,
}

impl DriverAbi {
    pub fn for_version(version: DriverVersion, allow_unqualified: bool) -> Result<Self, String> {
        let Some(node) = VERSION_NODES.iter().find(|n| n.version == version) else {
            return Err(format!("unsupported NVIDIA driver version {version}"));
        };
        if node.status == DriverSupportStatus::Unqualified && !allow_unqualified {
            return Err(format!("unqualified NVIDIA driver version {version}"));
        }
        Ok(Self {
            status: node.status,
            profile: node.profile,
        })
    }

    pub const fn version_nodes() -> &'static [VersionNode] {
        VERSION_NODES
    }

    pub const fn status(&self) -> DriverSupportStatus {
        self.status
    }

    pub const fn profile(&self) -> AbiProfile {
        self.profile
    }

    pub const fn rm_control(&self, cmd: u32) -> Option<RmControlSpec> {
        match cmd {
            constants::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES => Some(RmControlSpec {
                name: "NV0000_CTRL_CMD_SYSTEM_GET_FEATURES",
                kind: IoctlKind::Simple { size: 4 },
            }),
            constants::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2 => {
                let size = match self.profile {
                    AbiProfile::R550 => 776,
                    AbiProfile::R570
                    | AbiProfile::R580Dot178
                    | AbiProfile::R580
                    | AbiProfile::R595
                    | AbiProfile::R615
                    | AbiProfile::R620 => 1032,
                };
                Some(RmControlSpec {
                    name: "NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2",
                    kind: IoctlKind::Simple { size },
                })
            }
            constants::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 => Some(RmControlSpec {
                name: "NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2",
                kind: IoctlKind::Simple { size: 32 },
            }),
            _ => None,
        }
    }
}

#[allow(dead_code)]
pub mod structs {
    use super::{NvHandle, NvP64, align_of, offset_of, size_of};

    fn check_len(bytes: &[u8], expected: usize) -> Result<(), String> {
        if bytes.len() < expected {
            return Err(format!(
                "ABI buffer too short: need at least {expected} bytes, got {}",
                bytes.len()
            ));
        }
        Ok(())
    }

    fn read_u16(b: &[u8], off: usize) -> u16 {
        u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
    }

    fn read_u32(b: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
    }

    fn read_i32(b: &[u8], off: usize) -> i32 {
        i32::from_le_bytes(b[off..off + 4].try_into().unwrap())
    }

    fn read_u64(b: &[u8], off: usize) -> u64 {
        u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
    }

    fn write_u32(b: &mut [u8], off: usize, v: u32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn write_i32(b: &mut [u8], off: usize, v: i32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn write_u64(b: &mut [u8], off: usize, v: u64) {
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    /// `NVOS00_PARAMETERS` (size=16, align=4).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Nvos00Parameters {
        pub h_root: NvHandle,
        pub h_object_parent: NvHandle,
        pub h_object_old: NvHandle,
        pub status: u32,
    }

    impl Nvos00Parameters {
        pub const SIZE: usize = 16;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                h_root: NvHandle(read_u32(bytes, 0)),
                h_object_parent: NvHandle(read_u32(bytes, 4)),
                h_object_old: NvHandle(read_u32(bytes, 8)),
                status: read_u32(bytes, 12),
            })
        }

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_u32(&mut b, 0, self.h_root.0);
            write_u32(&mut b, 4, self.h_object_parent.0);
            write_u32(&mut b, 8, self.h_object_old.0);
            write_u32(&mut b, 12, self.status);
            b
        }
    }

    /// `NVOS21_PARAMETERS` (size=32, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Nvos21Parameters {
        pub h_root: NvHandle,
        pub h_object_parent: NvHandle,
        pub h_object_new: NvHandle,
        pub h_class: u32,
        pub p_alloc_parms: NvP64,
        pub params_size: u32,
        pub status: u32,
    }

    impl Nvos21Parameters {
        pub const SIZE: usize = 32;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                h_root: NvHandle(read_u32(bytes, 0)),
                h_object_parent: NvHandle(read_u32(bytes, 4)),
                h_object_new: NvHandle(read_u32(bytes, 8)),
                h_class: read_u32(bytes, 12),
                p_alloc_parms: NvP64(read_u64(bytes, 16)),
                params_size: read_u32(bytes, 24),
                status: read_u32(bytes, 28),
            })
        }

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_u32(&mut b, 0, self.h_root.0);
            write_u32(&mut b, 4, self.h_object_parent.0);
            write_u32(&mut b, 8, self.h_object_new.0);
            write_u32(&mut b, 12, self.h_class);
            write_u64(&mut b, 16, self.p_alloc_parms.0);
            write_u32(&mut b, 24, self.params_size);
            write_u32(&mut b, 28, self.status);
            b
        }
    }

    /// `NVOS33_PARAMETERS` (size=48, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Nvos33Parameters {
        pub h_client: NvHandle,
        pub h_device: NvHandle,
        pub h_memory: NvHandle,
        pub offset: u64,
        pub length: u64,
        pub p_linear_address: NvP64,
        pub status: u32,
        pub flags: u32,
    }

    impl Nvos33Parameters {
        pub const SIZE: usize = 48;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                h_client: NvHandle(read_u32(bytes, 0)),
                h_device: NvHandle(read_u32(bytes, 4)),
                h_memory: NvHandle(read_u32(bytes, 8)),
                offset: read_u64(bytes, 16),
                length: read_u64(bytes, 24),
                p_linear_address: NvP64(read_u64(bytes, 32)),
                status: read_u32(bytes, 40),
                flags: read_u32(bytes, 44),
            })
        }

        pub fn write_bytes(&self, dst: &mut [u8]) {
            dst[..Self::SIZE].fill(0);
            write_u32(dst, 0, self.h_client.0);
            write_u32(dst, 4, self.h_device.0);
            write_u32(dst, 8, self.h_memory.0);
            write_u64(dst, 16, self.offset);
            write_u64(dst, 24, self.length);
            write_u64(dst, 32, self.p_linear_address.0);
            write_u32(dst, 40, self.status);
            write_u32(dst, 44, self.flags);
        }
    }

    /// `nv_ioctl_nvos33_parameters_with_fd` (size=56, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct NvIoctlNvos33ParametersWithFd {
        pub params: Nvos33Parameters,
        pub fd: i32,
    }

    impl NvIoctlNvos33ParametersWithFd {
        pub const SIZE: usize = 56;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                params: Nvos33Parameters::from_bytes(&bytes[..Nvos33Parameters::SIZE])?,
                fd: read_i32(bytes, 48),
            })
        }

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            self.params.write_bytes(&mut b[..Nvos33Parameters::SIZE]);
            write_i32(&mut b, 48, self.fd);
            b
        }
    }

    /// `NVOS54_PARAMETERS` (size=32, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Nvos54Parameters {
        pub h_client: NvHandle,
        pub h_object: NvHandle,
        pub cmd: u32,
        pub flags: u32,
        pub params: NvP64,
        pub params_size: u32,
        pub status: u32,
    }

    impl Nvos54Parameters {
        pub const SIZE: usize = 32;

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_u32(&mut b, 0, self.h_client.0);
            write_u32(&mut b, 4, self.h_object.0);
            write_u32(&mut b, 8, self.cmd);
            write_u32(&mut b, 12, self.flags);
            write_u64(&mut b, 16, self.params.0);
            write_u32(&mut b, 24, self.params_size);
            write_u32(&mut b, 28, self.status);
            b
        }
    }

    /// `NV0080_ALLOC_PARAMETERS` (size=56, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Nv0080AllocParameters {
        pub device_id: u32,
        pub h_client_share: NvHandle,
        pub h_target_client: NvHandle,
        pub h_target_device: NvHandle,
        pub flags: u32,
        pub va_space_size: u64,
        pub va_start_internal: u64,
        pub va_limit_internal: u64,
        pub va_mode: u32,
    }

    impl Nv0080AllocParameters {
        pub const SIZE: usize = 56;

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_u32(&mut b, 0, self.device_id);
            write_u32(&mut b, 4, self.h_client_share.0);
            write_u32(&mut b, 8, self.h_target_client.0);
            write_u32(&mut b, 12, self.h_target_device.0);
            write_u32(&mut b, 16, self.flags);
            write_u64(&mut b, 24, self.va_space_size);
            write_u64(&mut b, 32, self.va_start_internal);
            write_u64(&mut b, 40, self.va_limit_internal);
            write_u32(&mut b, 48, self.va_mode);
            b
        }
    }

    /// `NV2080_ALLOC_PARAMETERS` (size=4, align=4).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Nv2080AllocParameters {
        pub sub_device_id: u32,
    }

    impl Nv2080AllocParameters {
        pub const SIZE: usize = 4;

        pub fn to_bytes(&self) -> Vec<u8> {
            self.sub_device_id.to_le_bytes().to_vec()
        }
    }

    /// `NV_MEMORY_ALLOCATION_PARAMS` (size=128, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct NvMemoryAllocationParams {
        pub owner: u32,
        pub type_: u32,
        pub flags: u32,
        pub width: u32,
        pub height: u32,
        pub pitch: i32,
        pub attr: u32,
        pub attr2: u32,
        pub format: u32,
        pub compr_covg: u32,
        pub zcull_covg: u32,
        pub range_lo: u64,
        pub range_hi: u64,
        pub size: u64,
        pub alignment: u64,
        pub offset: u64,
        pub limit: u64,
        pub address: NvP64,
        pub ctag_offset: u32,
        pub h_va_space: NvHandle,
        pub internalflags: u32,
        pub tag: u32,
        pub numa_node: i32,
    }

    impl NvMemoryAllocationParams {
        pub const SIZE: usize = 128;

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_u32(&mut b, 0, self.owner);
            write_u32(&mut b, 4, self.type_);
            write_u32(&mut b, 8, self.flags);
            write_u32(&mut b, 12, self.width);
            write_u32(&mut b, 16, self.height);
            write_i32(&mut b, 20, self.pitch);
            write_u32(&mut b, 24, self.attr);
            write_u32(&mut b, 28, self.attr2);
            write_u32(&mut b, 32, self.format);
            write_u32(&mut b, 36, self.compr_covg);
            write_u32(&mut b, 40, self.zcull_covg);
            write_u64(&mut b, 48, self.range_lo);
            write_u64(&mut b, 56, self.range_hi);
            write_u64(&mut b, 64, self.size);
            write_u64(&mut b, 72, self.alignment);
            write_u64(&mut b, 80, self.offset);
            write_u64(&mut b, 88, self.limit);
            write_u64(&mut b, 96, self.address.0);
            write_u32(&mut b, 104, self.ctag_offset);
            write_u32(&mut b, 108, self.h_va_space.0);
            write_u32(&mut b, 112, self.internalflags);
            write_u32(&mut b, 116, self.tag);
            write_i32(&mut b, 120, self.numa_node);
            b
        }
    }

    /// `nv_pci_info_t` (size=12, align=4).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct NvPciInfo {
        pub domain: u32,
        pub bus: u8,
        pub slot: u8,
        pub function: u8,
        pub vendor_id: u16,
        pub device_id: u16,
    }

    impl NvPciInfo {
        pub const SIZE: usize = 12;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                domain: read_u32(bytes, 0),
                bus: bytes[4],
                slot: bytes[5],
                function: bytes[6],
                vendor_id: read_u16(bytes, 8),
                device_id: read_u16(bytes, 10),
            })
        }
    }

    /// `nv_ioctl_card_info_t` (size=72, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct NvIoctlCardInfo {
        pub valid: u8,
        pub pci_info: NvPciInfo,
        pub gpu_id: u32,
        pub interrupt_line: u16,
        pub reg_address: u64,
        pub reg_size: u64,
        pub fb_address: u64,
        pub fb_size: u64,
        pub minor_number: u32,
        pub dev_name: [u8; 10],
    }

    impl NvIoctlCardInfo {
        pub const SIZE: usize = 72;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            let mut dev_name = [0u8; 10];
            dev_name.copy_from_slice(&bytes[60..70]);
            Ok(Self {
                valid: bytes[0],
                pci_info: NvPciInfo::from_bytes(&bytes[4..])?,
                gpu_id: read_u32(bytes, 16),
                interrupt_line: read_u16(bytes, 20),
                reg_address: read_u64(bytes, 24),
                reg_size: read_u64(bytes, 32),
                fb_address: read_u64(bytes, 40),
                fb_size: read_u64(bytes, 48),
                minor_number: read_u32(bytes, 56),
                dev_name,
            })
        }
    }

    /// `nv_ioctl_register_fd_t` (size=4, align=4).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct NvIoctlRegisterFd {
        pub ctl_fd: i32,
    }

    impl NvIoctlRegisterFd {
        pub const SIZE: usize = 4;

        pub fn to_bytes(&self) -> Vec<u8> {
            self.ctl_fd.to_le_bytes().to_vec()
        }
    }

    /// `UVM_INITIALIZE_PARAMS` (size=16, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct UvmInitializeParams {
        pub flags: u64,
        pub rm_status: u32,
    }

    impl UvmInitializeParams {
        pub const SIZE: usize = 16;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                flags: read_u64(bytes, 0),
                rm_status: read_u32(bytes, 8),
            })
        }

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_u64(&mut b, 0, self.flags);
            write_u32(&mut b, 8, self.rm_status);
            b
        }
    }

    /// `UVM_MM_INITIALIZE_PARAMS` (size=8, align=4).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct UvmMmInitializeParams {
        pub uvm_fd: i32,
        pub rm_status: u32,
    }

    impl UvmMmInitializeParams {
        pub const SIZE: usize = 8;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                uvm_fd: read_i32(bytes, 0),
                rm_status: read_u32(bytes, 4),
            })
        }

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_i32(&mut b, 0, self.uvm_fd);
            write_u32(&mut b, 4, self.rm_status);
            b
        }
    }

    /// `UVM_VALIDATE_VA_RANGE_PARAMS` (size=24, align=8).
    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct UvmValidateVaRangeParams {
        pub base: u64,
        pub length: u64,
        pub rm_status: u32,
    }

    impl UvmValidateVaRangeParams {
        pub const SIZE: usize = 24;

        pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
            check_len(bytes, Self::SIZE)?;
            Ok(Self {
                base: read_u64(bytes, 0),
                length: read_u64(bytes, 8),
                rm_status: read_u32(bytes, 16),
            })
        }

        pub fn to_bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; Self::SIZE];
            write_u64(&mut b, 0, self.base);
            write_u64(&mut b, 8, self.length);
            write_u32(&mut b, 16, self.rm_status);
            b
        }
    }

    const _: () = {
        assert!(size_of::<Nvos00Parameters>() == 16);
        assert!(align_of::<Nvos00Parameters>() == 4);
        assert!(size_of::<Nvos21Parameters>() == 32);
        assert!(align_of::<Nvos21Parameters>() == 8);
        assert!(offset_of!(Nvos21Parameters, p_alloc_parms) == 16);
        assert!(size_of::<Nvos33Parameters>() == 48);
        assert!(align_of::<Nvos33Parameters>() == 8);
        assert!(size_of::<NvIoctlNvos33ParametersWithFd>() == 56);
        assert!(align_of::<NvIoctlNvos33ParametersWithFd>() == 8);
        assert!(offset_of!(NvIoctlNvos33ParametersWithFd, fd) == 48);
        assert!(size_of::<Nvos54Parameters>() == 32);
        assert!(align_of::<Nvos54Parameters>() == 8);
        assert!(offset_of!(Nvos54Parameters, params) == 16);
        assert!(offset_of!(Nvos54Parameters, status) == 28);
        assert!(size_of::<Nv0080AllocParameters>() == 56);
        assert!(align_of::<Nv0080AllocParameters>() == 8);
        assert!(size_of::<Nv2080AllocParameters>() == 4);
        assert!(align_of::<Nv2080AllocParameters>() == 4);
        assert!(size_of::<NvMemoryAllocationParams>() == 128);
        assert!(align_of::<NvMemoryAllocationParams>() == 8);
        assert!(size_of::<NvPciInfo>() == 12);
        assert!(align_of::<NvPciInfo>() == 4);
        assert!(size_of::<NvIoctlCardInfo>() == 72);
        assert!(align_of::<NvIoctlCardInfo>() == 8);
        assert!(offset_of!(NvIoctlCardInfo, pci_info) == 4);
        assert!(offset_of!(NvIoctlCardInfo, minor_number) == 56);
        assert!(size_of::<NvIoctlRegisterFd>() == 4);
        assert!(align_of::<NvIoctlRegisterFd>() == 4);
        assert!(size_of::<UvmInitializeParams>() == 16);
        assert!(align_of::<UvmInitializeParams>() == 8);
        assert!(size_of::<UvmMmInitializeParams>() == 8);
        assert!(align_of::<UvmMmInitializeParams>() == 4);
        assert!(size_of::<UvmValidateVaRangeParams>() == 24);
        assert!(align_of::<UvmValidateVaRangeParams>() == 8);
    };
}
