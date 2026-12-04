//! NVIDIA ioctl/RM/UVM constants, GPU identity types, wire parameter codecs,
//! and proxy error types.

use std::fmt;

use crate::passthrough::PassthroughError;

// ---------------------------------------------------------------------------
// NVIDIA ioctl command numbers & constants (public Linux open-gpu ABI values)
// ---------------------------------------------------------------------------

/// Maximum number of GPU entries in NVIDIA's `NV_ESC_CARD_INFO` / `GET_ATTACHED_IDS`.
pub const NV_MAX_DEVICES: usize = 32;

/// Sentinel marking an empty/invalid GPU slot in `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`.
pub const NV0000_CTRL_GPU_INVALID_ID: u32 = 0xFFFF_FFFF;

/// Frontend escape ioctl: query card info table (`nv_ioctl_card_info_t[32]`).
pub const NV_ESC_CARD_INFO: u64 = 0x00C8;
/// Frontend escape ioctl: register frontend FD with control FD.
pub const NV_ESC_REGISTER_FD: u64 = 0x00C9;
/// Frontend escape ioctl: check driver version string.
pub const NV_ESC_CHECK_VERSION_STR: u64 = 0x00D2;
/// Frontend escape ioctl: attach GPU IDs to an open frontend FD.
pub const NV_ESC_ATTACH_GPUS_TO_FD: u64 = 0x00D4;

/// RM escape ioctl: allocate memory object.
pub const NV_ESC_RM_ALLOC_MEMORY: u64 = 0x0027;
/// RM escape ioctl: free RM object.
pub const NV_ESC_RM_FREE: u64 = 0x0029;
/// RM escape ioctl: RM control command dispatch.
pub const NV_ESC_RM_CONTROL: u64 = 0x002A;
/// RM escape ioctl: allocate RM object / client.
pub const NV_ESC_RM_ALLOC: u64 = 0x002B;
/// RM escape ioctl: duplicate RM object across clients.
pub const NV_ESC_RM_DUP_OBJECT: u64 = 0x0034;

/// RM control command: query list of attached GPU IDs.
pub const NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS: u32 = 0x0000_0201;
/// RM control command: query GPU ID info (v2) including device instance.
pub const NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2: u32 = 0x0000_0205;
/// RM control command: query GPU UUID by GPU ID.
pub const NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID: u32 = 0x0000_0213;
/// RM control command: query list of probed GPU IDs.
pub const NV0000_CTRL_CMD_GPU_GET_PROBED_IDS: u32 = 0x0000_0214;
/// RM control command: query MIG partitions (requires `MIG` capability).
pub const NV2080_CTRL_CMD_GPU_GET_PARTITIONS: u32 = 0x2080_2701;
/// RM control command: query 3D graphics engine info (requires `GRAPHICS`).
pub const NV2080_CTRL_CMD_GR_GET_INFO: u32 = 0x2080_1201;
/// RM control command: query video decode/encode capabilities (requires `VIDEO`).
pub const NV0080_CTRL_CMD_BSP_GET_CAPS: u32 = 0x0080_1C01;
/// RM control command: oversized (1 GiB) NVD debug dump control — ALWAYS refused.
pub const NV0000_CTRL_CMD_NVD_GET_DUMP: u32 = 0x0000_0601;

/// Checkpoint helper control commands permitted through an armed [`super::SnapshotGate`].
pub const NV_CTRL_CMD_CHECKPOINT_LOCK: u32 = 0x0000_CF01;
pub const NV_CTRL_CMD_CHECKPOINT_SAVE: u32 = 0x0000_CF02;
pub const NV_CTRL_CMD_CHECKPOINT_RESTORE: u32 = 0x0000_CF03;
pub const NV_CTRL_CMD_CHECKPOINT_UNLOCK: u32 = 0x0000_CF04;

/// UVM ioctl: initialize `/dev/nvidia-uvm`.
pub const UVM_INITIALIZE: u64 = 0x3000_0001;
/// UVM ioctl: deinitialize `/dev/nvidia-uvm`.
pub const UVM_DEINITIALIZE: u64 = 0x3000_0002;
/// UVM ioctl: register GPU UUID with UVM.
pub const UVM_REGISTER_GPU: u64 = 0x3000_0025;
/// UVM ioctl: allocate managed unified memory range.
pub const UVM_ALLOC_MANAGED: u64 = 0x3000_0030;
/// UVM ioctl: free managed unified memory range.
pub const UVM_FREE_MANAGED: u64 = 0x3000_0031;

/// Flag forced on [`UVM_INITIALIZE`] so broker/stub processes share UVM descriptors cleanly.
pub const UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE: u64 = 0x0000_0002;

/// RM class IDs used by [`NvRmAllocParams`].
pub const NV01_ROOT_CLIENT: u32 = 0x0000_0041;
pub const NV01_DEVICE_0: u32 = 0x0000_0080;
pub const NV20_SUBDEVICE_0: u32 = 0x0000_2080;
pub const NV_CLASS_COMPUTE_CONTEXT: u32 = 0x0000_C7C0;
pub const NV_CLASS_DEVICE_MEMORY: u32 = 0x0000_003E;
pub const NV_CLASS_HOST_PINNED_MEMORY: u32 = 0x0000_0071;
pub const NV_CLASS_GRAPHICS_CONTEXT: u32 = 0x0000_C797;
pub const NV_CLASS_VIDEO_CONTEXT: u32 = 0x0000_C7B0;
pub const NV_CLASS_MIG_PARTITION_REF: u32 = 0x0000_C637;
pub const NV_CLASS_IMEX_SESSION: u32 = 0x0000_00F1;
pub const NV_CLASS_SHAREABLE_EXPORT: u32 = 0x0000_00FA;
pub const NV_CLASS_MULTICAST_OBJECT: u32 = 0x0000_00FB;

/// Base for virtualized guest GPU IDs (renumbered deterministically `0..N`).
pub const VIRTUAL_GPU_ID_BASE: u32 = 0x0001_0000;

/// Maximum per-object VRAM or UVM allocation size accepted by the NVIDIA proxy (16 TiB).
pub const MAX_GPU_ALLOC_BYTES: u64 = 16 * 1024 * 1024 * 1024 * 1024;

// ---------------------------------------------------------------------------
// GPU Identity, MIG assignment, and Wire Parameter Codecs (zero unsafe)
// ---------------------------------------------------------------------------

/// 16-byte GPU or MIG Compute Instance UUID.
#[derive(Copy, Clone, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct GpuUuid(pub [u8; 16]);

impl GpuUuid {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Debug for GpuUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GpuUuid({self})")
    }
}

impl fmt::Display for GpuUuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "GPU-{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            b[0],
            b[1],
            b[2],
            b[3],
            b[4],
            b[5],
            b[6],
            b[7],
            b[8],
            b[9],
            b[10],
            b[11],
            b[12],
            b[13],
            b[14],
            b[15]
        )
    }
}

/// Assignment of a specific MIG GPU Instance (GI) and Compute Instance (CI) slice.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigSliceAssignment {
    pub gi_id: u32,
    pub ci_id: u32,
    /// Host `/dev/nvidia-caps/nvidia-cap<gi_cap_minor>` minor for the GPU Instance.
    pub gi_cap_minor: u32,
    /// Host `/dev/nvidia-caps/nvidia-cap<ci_cap_minor>` minor for the Compute Instance.
    pub ci_cap_minor: u32,
    /// Profile name (e.g. `"1g.10gb"`, `"3g.40gb"`).
    pub slice_profile: String,
    /// Guest-visible MIG Compute Instance UUID.
    pub mig_uuid: GpuUuid,
    /// Slice VRAM capacity in bytes.
    pub memory_bytes: u64,
}

/// A PCI location, `domain:bus:slot.function`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PciLocation {
    pub domain: u32,
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
}

/// Description of a physical host GPU (or MIG slice) assigned to a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostGpuConfig {
    pub host_minor: u32,
    pub host_gpu_id: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
    pub model_name: String,
    pub driver_version: String,
    pub uuid: GpuUuid,
    pub total_vram_bytes: u64,
    pub mig_slice: Option<MigSliceAssignment>,
    /// UUID the guest sees; `None`: the host's. The proxy never makes one up.
    pub guest_uuid: Option<GpuUuid>,
    /// PCI location the guest sees; `None`: the host's.
    pub guest_pci: Option<PciLocation>,
}

/// Guest-virtualized GPU assignment with virtual minor & instance strictly `0..N`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssignedGpu {
    /// Strictly contiguous `0..N` guest-visible device minor & device instance.
    pub virtual_index: u32,
    /// Guest-visible virtual GPU ID (translated to/from `host_gpu_id` at the proxy).
    pub virtual_gpu_id: u32,
    pub host_minor: u32,
    pub host_gpu_id: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
    pub model_name: String,
    pub driver_version: String,
    /// Physical GPU UUID (or MIG slice UUID when querying guest-visible UUID).
    pub host_uuid: GpuUuid,
    pub total_vram_bytes: u64,
    pub mig_slice: Option<MigSliceAssignment>,
    /// UUID the guest sees outside a MIG slice.
    pub guest_uuid: GpuUuid,
    /// PCI location the guest sees; `None`: the host's.
    pub guest_pci: Option<PciLocation>,
}

impl AssignedGpu {
    /// UUID exposed to the guest (`mig_uuid` when running on a MIG slice, otherwise `guest_uuid`).
    pub fn visible_uuid(&self) -> GpuUuid {
        self.mig_slice
            .as_ref()
            .map_or(self.guest_uuid, |m| m.mig_uuid)
    }

    /// Host character device path (`/dev/nvidia<host_minor>`).
    pub fn host_device_path(&self) -> String {
        format!("/dev/nvidia{}", self.host_minor)
    }
}

/// Fixed 32-byte wire entry inside `NV_ESC_CARD_INFO`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NvCardInfoEntry {
    pub valid: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
    pub gpu_id: u32,
    pub minor_number: u32,
    pub flags: u32,
}

impl NvCardInfoEntry {
    pub const WIRE_LEN: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.valid.to_le_bytes());
        dst[4..8].copy_from_slice(&self.pci_domain.to_le_bytes());
        dst[8] = self.pci_bus;
        dst[9] = self.pci_slot;
        dst[10] = self.pci_function;
        dst[11] = 0;
        dst[12..14].copy_from_slice(&self.pci_vendor_id.to_le_bytes());
        dst[14..16].copy_from_slice(&self.pci_device_id.to_le_bytes());
        dst[16..20].copy_from_slice(&self.gpu_id.to_le_bytes());
        dst[20..24].copy_from_slice(&self.minor_number.to_le_bytes());
        dst[24..28].copy_from_slice(&self.flags.to_le_bytes());
        dst[28..32].copy_from_slice(&0u32.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "NV_ESC_CARD_INFO entry too short".into(),
            ));
        }
        Ok(Self {
            valid: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            pci_domain: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            pci_bus: src[8],
            pci_slot: src[9],
            pci_function: src[10],
            pci_vendor_id: u16::from_le_bytes(src[12..14].try_into().unwrap()),
            pci_device_id: u16::from_le_bytes(src[14..16].try_into().unwrap()),
            gpu_id: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            minor_number: u32::from_le_bytes(src[20..24].try_into().unwrap()),
            flags: u32::from_le_bytes(src[24..28].try_into().unwrap()),
        })
    }
}

/// Wire parameter block for `NV_ESC_RM_ALLOC` (40 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NvRmAllocParams {
    pub h_root: u32,
    pub h_object_parent: u32,
    pub h_object_new: u32,
    pub h_class: u32,
    /// Class-specific scalar argument (e.g. VRAM bytes, virtual GPU index, pin ID, GI/CI packed).
    pub arg0: u64,
    pub arg1: u64,
    pub status: u32,
    pub reserved: u32,
}

impl NvRmAllocParams {
    pub const WIRE_LEN: usize = 40;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&self.h_root.to_le_bytes());
        out[4..8].copy_from_slice(&self.h_object_parent.to_le_bytes());
        out[8..12].copy_from_slice(&self.h_object_new.to_le_bytes());
        out[12..16].copy_from_slice(&self.h_class.to_le_bytes());
        out[16..24].copy_from_slice(&self.arg0.to_le_bytes());
        out[24..32].copy_from_slice(&self.arg1.to_le_bytes());
        out[32..36].copy_from_slice(&self.status.to_le_bytes());
        out[36..40].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "NV_ESC_RM_ALLOC param too short".into(),
            ));
        }
        Ok(Self {
            h_root: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            h_object_parent: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            h_object_new: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            h_class: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            arg0: u64::from_le_bytes(src[16..24].try_into().unwrap()),
            arg1: u64::from_le_bytes(src[24..32].try_into().unwrap()),
            status: u32::from_le_bytes(src[32..36].try_into().unwrap()),
            reserved: u32::from_le_bytes(src[36..40].try_into().unwrap()),
        })
    }
}

/// Wire parameter block for `NV_ESC_RM_FREE` (16 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NvRmFreeParams {
    pub h_root: u32,
    pub h_object_parent: u32,
    pub h_object_old: u32,
    pub status: u32,
}

impl NvRmFreeParams {
    pub const WIRE_LEN: usize = 16;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&self.h_root.to_le_bytes());
        out[4..8].copy_from_slice(&self.h_object_parent.to_le_bytes());
        out[8..12].copy_from_slice(&self.h_object_old.to_le_bytes());
        out[12..16].copy_from_slice(&self.status.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "NV_ESC_RM_FREE param too short".into(),
            ));
        }
        Ok(Self {
            h_root: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            h_object_parent: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            h_object_old: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            status: u32::from_le_bytes(src[12..16].try_into().unwrap()),
        })
    }
}

/// Wire header for `NV_ESC_RM_CONTROL` (24-byte header followed by inline `params_size` payload).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NvRmControlHeader {
    pub h_client: u32,
    pub h_object: u32,
    pub cmd: u32,
    pub flags: u32,
    pub params_size: u32,
    pub status: u32,
}

impl NvRmControlHeader {
    pub const WIRE_LEN: usize = 24;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.h_client.to_le_bytes());
        dst[4..8].copy_from_slice(&self.h_object.to_le_bytes());
        dst[8..12].copy_from_slice(&self.cmd.to_le_bytes());
        dst[12..16].copy_from_slice(&self.flags.to_le_bytes());
        dst[16..20].copy_from_slice(&self.params_size.to_le_bytes());
        dst[20..24].copy_from_slice(&self.status.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "NV_ESC_RM_CONTROL header too short".into(),
            ));
        }
        Ok(Self {
            h_client: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            h_object: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            cmd: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            flags: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            params_size: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            status: u32::from_le_bytes(src[20..24].try_into().unwrap()),
        })
    }
}

/// Payload for `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2` (32 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Nv0000GpuIdInfoV2 {
    pub gpu_id: u32,
    pub gpu_flags: u32,
    pub device_instance: u32,
    pub sub_device_instance: u32,
    pub pci_domain: u32,
    pub pci_bus: u8,
    pub pci_slot: u8,
    pub pci_function: u8,
    pub mig_enabled: u8,
    pub pci_vendor_id: u16,
    pub pci_device_id: u16,
    pub reserved: u32,
}

impl Nv0000GpuIdInfoV2 {
    pub const WIRE_LEN: usize = 32;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.gpu_id.to_le_bytes());
        dst[4..8].copy_from_slice(&self.gpu_flags.to_le_bytes());
        dst[8..12].copy_from_slice(&self.device_instance.to_le_bytes());
        dst[12..16].copy_from_slice(&self.sub_device_instance.to_le_bytes());
        dst[16..20].copy_from_slice(&self.pci_domain.to_le_bytes());
        dst[20] = self.pci_bus;
        dst[21] = self.pci_slot;
        dst[22] = self.pci_function;
        dst[23] = self.mig_enabled;
        dst[24..26].copy_from_slice(&self.pci_vendor_id.to_le_bytes());
        dst[26..28].copy_from_slice(&self.pci_device_id.to_le_bytes());
        dst[28..32].copy_from_slice(&self.reserved.to_le_bytes());
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 payload too short".into(),
            ));
        }
        Ok(Self {
            gpu_id: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            gpu_flags: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            device_instance: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            sub_device_instance: u32::from_le_bytes(src[12..16].try_into().unwrap()),
            pci_domain: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            pci_bus: src[20],
            pci_slot: src[21],
            pci_function: src[22],
            mig_enabled: src[23],
            pci_vendor_id: u16::from_le_bytes(src[24..26].try_into().unwrap()),
            pci_device_id: u16::from_le_bytes(src[26..28].try_into().unwrap()),
            reserved: u32::from_le_bytes(src[28..32].try_into().unwrap()),
        })
    }
}

/// Payload for `NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID` (24 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Nv0000GpuUuidParams {
    pub gpu_id: u32,
    pub flags: u32,
    pub uuid: GpuUuid,
}

impl Nv0000GpuUuidParams {
    pub const WIRE_LEN: usize = 24;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.gpu_id.to_le_bytes());
        dst[4..8].copy_from_slice(&self.flags.to_le_bytes());
        dst[8..24].copy_from_slice(self.uuid.as_bytes());
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID payload too short".into(),
            ));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&src[8..24]);
        Ok(Self {
            gpu_id: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            flags: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            uuid: GpuUuid(uuid),
        })
    }
}

/// Single MIG partition entry returned in `NV2080_CTRL_CMD_GPU_GET_PARTITIONS` (28 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NvMigPartitionEntry {
    pub valid: u32,
    pub gi_id: u32,
    pub ci_id: u32,
    pub uuid: GpuUuid,
}

impl NvMigPartitionEntry {
    pub const WIRE_LEN: usize = 28;
    pub const MAX_ENTRIES: usize = 8;
    pub const TOTAL_WIRE_LEN: usize = 4 + Self::MAX_ENTRIES * Self::WIRE_LEN;

    pub fn encode(&self, dst: &mut [u8]) {
        dst[0..4].copy_from_slice(&self.valid.to_le_bytes());
        dst[4..8].copy_from_slice(&self.gi_id.to_le_bytes());
        dst[8..12].copy_from_slice(&self.ci_id.to_le_bytes());
        dst[12..28].copy_from_slice(self.uuid.as_bytes());
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "MIG partition entry too short".into(),
            ));
        }
        let mut uuid = [0u8; 16];
        uuid.copy_from_slice(&src[12..28]);
        Ok(Self {
            valid: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            gi_id: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            ci_id: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            uuid: GpuUuid(uuid),
        })
    }
}

/// Wire parameter block for `UVM_INITIALIZE` (16 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UvmInitializeParams {
    pub flags: u64,
    pub rm_status: u32,
    pub reserved: u32,
}

impl UvmInitializeParams {
    pub const WIRE_LEN: usize = 16;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..12].copy_from_slice(&self.rm_status.to_le_bytes());
        out[12..16].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "UVM_INITIALIZE param too short".into(),
            ));
        }
        Ok(Self {
            flags: u64::from_le_bytes(src[0..8].try_into().unwrap()),
            rm_status: u32::from_le_bytes(src[8..12].try_into().unwrap()),
            reserved: u32::from_le_bytes(src[12..16].try_into().unwrap()),
        })
    }
}

/// Wire parameter block for `UVM_ALLOC_MANAGED` / `UVM_FREE_MANAGED` (24 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UvmManagedAllocParams {
    pub h_client: u32,
    pub h_object: u32,
    pub bytes: u64,
    pub rm_status: u32,
    pub reserved: u32,
}

impl UvmManagedAllocParams {
    pub const WIRE_LEN: usize = 24;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&self.h_client.to_le_bytes());
        out[4..8].copy_from_slice(&self.h_object.to_le_bytes());
        out[8..16].copy_from_slice(&self.bytes.to_le_bytes());
        out[16..20].copy_from_slice(&self.rm_status.to_le_bytes());
        out[20..24].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, PassthroughError> {
        if src.len() < Self::WIRE_LEN {
            return Err(PassthroughError::ValidationFailed(
                "UVM managed alloc param too short".into(),
            ));
        }
        Ok(Self {
            h_client: u32::from_le_bytes(src[0..4].try_into().unwrap()),
            h_object: u32::from_le_bytes(src[4..8].try_into().unwrap()),
            bytes: u64::from_le_bytes(src[8..16].try_into().unwrap()),
            rm_status: u32::from_le_bytes(src[16..20].try_into().unwrap()),
            reserved: u32::from_le_bytes(src[20..24].try_into().unwrap()),
        })
    }
}

/// A call the ABI-wired proxy refused, by the number that selects its handler.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum DeniedCall {
    /// Frontend escape number (`_IOC_NR`).
    Frontend(u32),
    /// `NVOS54_PARAMETERS.cmd`, answered `NV_ERR_NOT_SUPPORTED` as gVisor does.
    Control(u32),
    /// Allocation class, answered `NV_ERR_INVALID_CLASS` as gVisor does.
    Alloc(u32),
    /// `/dev/nvidia-uvm` command.
    Uvm(u32),
    /// Every refusal once [`MAX_DENIED_KINDS`] distinct calls are counted.
    Other,
}

/// Distinct refused calls counted one by one; the guest chooses the keys.
pub const MAX_DENIED_KINDS: usize = 256;

/// Identifies whether an ioctl originates from untrusted guest threads or the
/// trusted checkpoint/restore helper.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum IoctlCaller {
    Guest,
    CheckpointHelper,
}

/// Errors specific to the NVIDIA proxy and snapshot gate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NvidiaError {
    /// Attempted to arm the snapshot gate before all CUDA locks returned.
    GateArmedBeforeLocks,
    /// Underlying passthrough error.
    Passthrough(PassthroughError),
}

impl fmt::Display for NvidiaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GateArmedBeforeLocks => write!(
                f,
                "cannot arm snapshot gate before all CUDA process locks have succeeded"
            ),
            Self::Passthrough(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for NvidiaError {}

impl From<PassthroughError> for NvidiaError {
    fn from(err: PassthroughError) -> Self {
        Self::Passthrough(err)
    }
}
