//! NVIDIA virtualized GPU proxy, enumeration filtering, MIG isolation,
//! UVM initialization rewrite, and snapshot gate.
//!
//! Responsibilities:
//! - Renumbers assigned host GPUs strictly from `0..N` in guest-visible minors,
//!   device instances, and virtual GPU IDs, hiding all unassigned host GPUs.
//! - Filters enumeration ioctls (`NV_ESC_CARD_INFO`,
//!   `NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS`, `NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2`,
//!   UUID queries, MIG partition queries) so `nvidia-smi` and CUDA observe only
//!   the sandbox's assigned GPU(s) or MIG compute instance.
//! - Enforces capability-segmented ioctl allowlists (`Compute`, `Utility`,
//!   `Graphics`, `Video`, `Mig`) plus the 1 MiB parameter block cap (refusing
//!   oversized debug controls).
//! - Forces `UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE` on `/dev/nvidia-uvm`
//!   initialization and tracks UVM allocations for pre-checkpoint refusal.
//! - Implements the [`SnapshotGate`] (`GateState`), armed ONLY after all CUDA
//!   process locks succeed, holding state-creating guest ioctls while allowing
//!   checkpoint helper calls through cleanly.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{ExtentRun, Prot};

use crate::abi::{
    AbiError, ClassId, DriverAbi, DriverCapabilities, DriverVersion, IoctlKind, IoctlSpec,
    RmAllocSpec, RmControlSpec, UvmIoctlSpec,
};
use crate::object_tree::{
    CascadeFreeReport, NonCheckpointableReason, RmClientHandle, RmObjectHandle, RmObjectKind,
    RmObjectTree, RmObjectTreeSnapshot,
};
use crate::passthrough::{
    BrokerFdId, BrokerTransport, CapabilityIoctlFilter, CapabilityMask, GuestFd, GuestFdTable,
    GuestMemory, IoctlCopyPolicy, IoctlTranslator, MAX_IOCTL_PARAM_BYTES, PassthroughDevice,
    PassthroughError, PassthroughFd, PollNotifier, TransientMapId, TransientMapping,
    VirtualDeviceKind, identity_fd_table,
};
use crate::pinned::{PinId, PinnedExtentTracker};

mod controls;
mod os_desc;
mod rm_alloc;
mod staged;
mod upgrade;
mod uvm;

pub use upgrade::{NvidiaUpgradeState, OsDescPinUpgradeEntry};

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

/// Checkpoint helper control commands permitted through an armed [`SnapshotGate`].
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

// ---------------------------------------------------------------------------
// Snapshot Gate
// ---------------------------------------------------------------------------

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

/// State of the proxy's pre-checkpoint ioctl gate.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GateState {
    /// Normal running state: allowed ioctls pass immediately.
    Open,
    /// Armed AFTER all CUDA process locks have succeeded: state-creating guest
    /// ioctls block until the gate opens while checkpoint helper ioctls pass through.
    Armed,
    /// Aborted by an urgent lease-deadline fence: held guest threads wake immediately.
    Fenced,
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

#[derive(Debug)]
struct GateInner {
    state: GateState,
    permanently_fenced: bool,
    held_waiters: usize,
    active_mutators: usize,
}

/// RAII guard tracking an in-flight state-mutating device open or ioctl so the
/// snapshot orchestrator can wait for all pre-arm mutators to finish before
/// auditing checkpointability or VRAM totals.
pub struct GateOperationGuard<'a> {
    gate: &'a SnapshotGate,
    tracked_mutator: bool,
}

impl Drop for GateOperationGuard<'_> {
    fn drop(&mut self) {
        if self.tracked_mutator {
            let mut inner = self.gate.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_mutators = inner.active_mutators.saturating_sub(1);
            if inner.active_mutators == 0 {
                self.gate.cv.notify_all();
            }
        }
    }
}

/// Synchronized snapshot gate preventing guest threads from opening new GPU
/// descriptors or creating new contexts, UVM allocations, or graphics/video
/// state between lock and unlock.
#[derive(Debug)]
pub struct SnapshotGate {
    inner: Mutex<GateInner>,
    cv: Condvar,
}

impl Default for SnapshotGate {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotGate {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(GateInner {
                state: GateState::Open,
                permanently_fenced: false,
                held_waiters: 0,
                active_mutators: 0,
            }),
            cv: Condvar::new(),
        }
    }

    /// Return current [`GateState`].
    pub fn state(&self) -> GateState {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).state
    }

    /// Number of guest threads currently blocked waiting on an armed gate.
    pub fn held_waiter_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_waiters
    }

    /// Number of state-mutating operations (device opens / allocations) currently in flight.
    pub fn active_mutator_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_mutators
    }

    /// Arm the gate ONLY once every CUDA process lock has returned.
    ///
    /// Passing `locks_acquired == false` returns [`NvidiaError::GateArmedBeforeLocks`].
    /// If the gate is already [`GateState::Fenced`], fencing is sticky and this
    /// returns `NvidiaError::Passthrough(PassthroughError::Fenced)`.
    pub fn arm_after_locks(&self, locks_acquired: bool) -> Result<(), NvidiaError> {
        if !locks_acquired {
            return Err(NvidiaError::GateArmedBeforeLocks);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced {
            return Err(NvidiaError::Passthrough(PassthroughError::Fenced));
        }
        inner.state = GateState::Armed;
        Ok(())
    }

    /// Wait until every in-flight state-mutating operation that entered before
    /// the gate was armed completes, aborting immediately if fenced.
    pub fn wait_active_mutators_drain(&self, timeout: Duration) -> Result<(), PassthroughError> {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.active_mutators > 0 {
            if inner.state == GateState::Fenced {
                return Err(PassthroughError::Fenced);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PassthroughError::DrainTimedOut {
                    remaining: inner.active_mutators,
                });
            }
            let (new_inner, wait_res) = self
                .cv
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = new_inner;
            if inner.state == GateState::Fenced {
                return Err(PassthroughError::Fenced);
            }
            if wait_res.timed_out() && inner.active_mutators > 0 {
                return Err(PassthroughError::DrainTimedOut {
                    remaining: inner.active_mutators,
                });
            }
        }
        if inner.state == GateState::Fenced {
            return Err(PassthroughError::Fenced);
        }
        Ok(())
    }

    /// Open the gate and release every held guest thread.
    ///
    /// Does NOT overwrite [`GateState::Fenced`]; clearing a lease fence requires
    /// an explicit [`Self::clear_fence`] call after control-plane lease confirmation.
    pub fn open(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced {
            return;
        }
        inner.state = GateState::Open;
        self.cv.notify_all();
    }

    /// Fence the gate (e.g., on lease deadline), waking all held guest threads
    /// immediately with [`PassthroughError::Fenced`].
    pub fn fence(&self) {
        self.set_fence(false);
    }

    fn set_fence(&self, permanent: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.permanently_fenced |= permanent;
        inner.state = GateState::Fenced;
        self.cv.notify_all();
    }

    /// Clear a lease fence after a fresh lease is granted, unless the proxy was abandoned.
    pub fn clear_fence(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced && !inner.permanently_fenced {
            inner.state = GateState::Open;
            self.cv.notify_all();
        }
    }

    /// Enter a gated operation, returning an RAII [`GateOperationGuard`] that
    /// tracks active mutators until the operation finishes.
    ///
    /// Only checkpoint-helper checkpoint-control calls (`helper_bypass == true`)
    /// pass through when [`GateState::Armed`]. State-creating guest operations
    /// block until the gate opens (or fail immediately if fenced).
    pub fn enter_operation(
        &self,
        helper_bypass: bool,
        creates_gpu_state: bool,
    ) -> Result<GateOperationGuard<'_>, PassthroughError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced {
            return Err(PassthroughError::Fenced);
        }
        if helper_bypass || !creates_gpu_state {
            return Ok(GateOperationGuard {
                gate: self,
                tracked_mutator: false,
            });
        }

        if inner.state == GateState::Armed {
            inner.held_waiters += 1;
            while inner.state == GateState::Armed {
                inner = self.cv.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
            inner.held_waiters = inner.held_waiters.saturating_sub(1);
            if inner.state == GateState::Fenced {
                return Err(PassthroughError::Fenced);
            }
        }

        inner.active_mutators += 1;
        Ok(GateOperationGuard {
            gate: self,
            tracked_mutator: true,
        })
    }

    /// Convenience non-guard check matching prior callers.
    pub fn check_or_wait(
        &self,
        caller: IoctlCaller,
        creates_gpu_state: bool,
    ) -> Result<(), PassthroughError> {
        let _guard =
            self.enter_operation(caller == IoctlCaller::CheckpointHelper, creates_gpu_state)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// NVIDIA Proxy
// ---------------------------------------------------------------------------

/// Convert a passthrough [`CapabilityMask`] into generated ABI [`DriverCapabilities`].
pub const fn capability_mask_to_driver_caps(mask: CapabilityMask) -> DriverCapabilities {
    let mut caps = DriverCapabilities::NONE;
    if mask.contains(CapabilityMask::COMPUTE) {
        caps = caps.union(DriverCapabilities::COMPUTE);
    }
    if mask.contains(CapabilityMask::UTILITY) {
        caps = caps.union(DriverCapabilities::UTILITY);
    }
    if mask.contains(CapabilityMask::GRAPHICS) {
        caps = caps.union(DriverCapabilities::GRAPHICS);
    }
    if mask.contains(CapabilityMask::VIDEO) {
        caps = caps.union(DriverCapabilities::VIDEO);
    }
    if mask.contains(CapabilityMask::MIG) {
        caps = caps.union(DriverCapabilities::MIG);
    }
    if mask.contains(CapabilityMask::PROFILING) {
        caps = caps.union(DriverCapabilities::PROFILING);
    }
    caps
}

/// Convert generated ABI [`DriverCapabilities`] into the closest [`CapabilityMask`].
pub const fn driver_caps_to_capability_mask(caps: DriverCapabilities) -> CapabilityMask {
    let mut mask = CapabilityMask::NONE;
    if caps.contains(DriverCapabilities::COMPUTE) {
        mask = mask.union(CapabilityMask::COMPUTE);
    }
    if caps.contains(DriverCapabilities::UTILITY) {
        mask = mask.union(CapabilityMask::UTILITY);
    }
    if caps.contains(DriverCapabilities::GRAPHICS) {
        mask = mask.union(CapabilityMask::GRAPHICS);
    }
    if caps.contains(DriverCapabilities::VIDEO) {
        mask = mask.union(CapabilityMask::VIDEO);
    }
    if caps.contains(DriverCapabilities::MIG) {
        mask = mask.union(CapabilityMask::MIG);
    }
    if caps.contains(DriverCapabilities::PROFILING) {
        mask = mask.union(CapabilityMask::PROFILING);
    }
    mask
}

fn map_abi_error(request: u64, err: AbiError) -> PassthroughError {
    match err {
        AbiError::PayloadTooLarge { size, max, .. } => PassthroughError::ParamTooLarge {
            len: size as usize,
            max: max as usize,
        },
        AbiError::CapabilityDenied { required, .. } => PassthroughError::IoctlDenied {
            request,
            required: driver_caps_to_capability_mask(required),
        },
        AbiError::UnboundedControlDenied { cmd, .. } => PassthroughError::IoctlDenied {
            request: u64::from(cmd),
            required: CapabilityMask::NONE,
        },
        AbiError::UnknownCommand(cmd) => PassthroughError::IoctlDenied {
            request: u64::from(cmd),
            required: CapabilityMask::NONE,
        },
        other => PassthroughError::ValidationFailed(other.to_string()),
    }
}

/// Real Linux ABI command number for `UVM_REGISTER_GPU` (`0x25`), distinct
/// from the synthetic `0x3000_0025` constant used by unit/mock tests.
const UVM_ABI_REGISTER_GPU: u64 = crate::abi::constants::UVM_REGISTER_GPU as u64;

/// Extracts the NVIDIA frontend escape number (`IOC_NR`) from either a bare escape
/// code or a 32-bit Linux `_IOC`-encoded request using `NV_IOCTL_MAGIC` (`'F'`).
fn extract_frontend_nr(request: u64) -> Option<u32> {
    if request <= 0xFF {
        return Some(request as u32);
    }
    if request <= u64::from(u32::MAX) {
        let magic = (request >> 8) & 0xFF;
        if magic == u64::from(crate::abi::constants::NV_IOCTL_MAGIC) {
            return Some((request & 0xFF) as u32);
        }
    }
    None
}

/// Validates that any Linux `_IOC`-encoded frontend request's `_IOC_SIZE`
/// (`(request >> 16) & 0x3FFF`) does not exceed the staged `param_len`, so
/// `nvidia.ko` can never read or write past the broker's staged arena slice.
fn validate_frontend_ioc_size(request: u64, param_len: usize) -> Result<(), PassthroughError> {
    if request > 0xFF {
        let ioc_size = ((request >> 16) & 0x3FFF) as usize;
        if ioc_size > param_len {
            return Err(PassthroughError::ValidationFailed(format!(
                "frontend ioctl 0x{request:08x} _IOC_SIZE ({ioc_size}) exceeds staged param_len ({param_len})"
            )));
        }
    }
    Ok(())
}

/// Returns `true` ONLY for `IoctlKind::Custom` frontend escapes that
/// `NvidiaTranslator` explicitly validates and translates. All other `Custom`
/// frontend escapes (such as `NV_ESC_IOCTL_XFER_CMD`, `NV_ESC_RM_VID_HEAP_CONTROL`,
/// `NV_ESC_RM_ALLOC_MEMORY`, `NV_ESC_RM_DUP_OBJECT`, `NV_ESC_RM_MAP_MEMORY`,
/// `NV_ESC_REGISTER_FD`, etc.) fail closed.
const fn is_implemented_frontend_custom(nr: u32) -> bool {
    use crate::abi::constants as c;
    matches!(
        nr,
        c::NV_ESC_CARD_INFO
            | c::NV_ESC_ATTACH_GPUS_TO_FD
            | c::NV_ESC_RM_ALLOC
            | c::NV_ESC_RM_FREE
            | c::NV_ESC_RM_CONTROL
    )
}

/// Returns `true` ONLY for audited pointer/FD-free `IoctlKind::Simple` frontend
/// escapes that neither leak unassigned host GPU topology nor create untracked
/// cross-client shared state (explicitly excludes `NV_ESC_RM_SHARE`).
const fn is_safe_frontend_simple(nr: u32) -> bool {
    use crate::abi::constants as c;
    matches!(
        nr,
        c::NV_ESC_CHECK_VERSION_STR
            | c::NV_ESC_SYS_PARAMS
            | c::NV_ESC_WAIT_OPEN_COMPLETE
            | c::NV_ESC_RM_MAP_MEMORY_DMA
            | c::NV_ESC_RM_UNMAP_MEMORY_DMA
    )
}

/// Returns `true` for `IoctlKind::Simple` RM controls that either leak
/// unassigned host GPU topology / host PIDs / physical UUIDs / sibling MIG
/// partitions, or accept untranslated raw host GPU IDs without proxy filtering.
const fn is_untranslated_topology_or_isolation_rm_control(cmd: u32) -> bool {
    use crate::abi::constants as c;
    matches!(
        cmd,
        // Client-level GPU topology / host-wide GPU ID lists / raw GPU ID inputs
        c::NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS
            | c::NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS
            | c::NV0000_CTRL_CMD_GPU_ATTACH_IDS
            | c::NV0000_CTRL_CMD_GPU_DETACH_IDS
            | c::NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID
            | c::NV0000_CTRL_CMD_GPU_WAIT_ATTACH_ID
            | c::NV0000_CTRL_CMD_GPU_GET_PCI_INFO
            | c::NV0000_CTRL_CMD_GPU_GET_UUID_INFO
            | c::NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE
            | c::NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS
            // Cross-process GPU accounting query taking raw host gpuId and pid (gVisor graphics only)
            | c::NV0000_CTRL_CMD_GPUACCT_GET_ACCOUNTING_STATE
            | c::NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO
            | c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_V2
            | c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX
            | c::NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY
            // Subdevice-level raw host GPU ID / physical UUID / cross-tenant PIDs /
            // unfiltered MIG partitions / remote NVLink peer topology
            | c::NV2080_CTRL_CMD_GPU_GET_ID
            | c::NV2080_CTRL_CMD_GPU_GET_GID_INFO
            | c::NV2080_CTRL_CMD_GPU_GET_PIDS
            | c::NV2080_CTRL_CMD_GPU_GET_PID_INFO
            | c::NV2080_CTRL_CMD_GPU_DESCRIBE_PARTITIONS
            | c::NV2080_CTRL_CMD_GPU_GET_ACTIVE_PARTITION_IDS
            | c::NV2080_CTRL_CMD_GPU_GET_PARTITION_CAPACITY
            | c::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS
            // Physical rack/IB GUID and chassis/slot/node host topology (gVisor fabric-imex|graphics only)
            | c::NV2080_CTRL_CMD_NVLINK_GET_PLATFORM_INFO
            // Card-wide active NVENC/NVFBC sessions across tenants (gVisor graphics only)
            | c::NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_STATS
            | c::NV2080_CTRL_GPU_GET_NVFBC_SW_SESSION_STATS
            // Host PCIe link error/utilization counters and peer-DBDF topology probe (gVisor graphics only)
            | c::NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS
            | c::NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS
            | c::NV2080_CTRL_CMD_BUS_GET_PCIE_REQ_ATOMICS_CAPS
            // Physical framebuffer page addresses (gVisor graphics only; also refused by the driver when unsupported)
            | c::NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES
            // Host/card-lifetime InfoROM BBX timestamps (gVisor graphics only; also refused by the driver when unsupported)
            | c::NV90E7_CTRL_CMD_BBX_GET_LAST_FLUSH_TIME
            | c::NV90E7_CTRL_CMD_BBX_GET_TIME_DATA
            // Host GPU / compute instance UUIDs (UVM expects the guest-visible ones)
            | c::NVC637_CTRL_CMD_GET_UUID
            | c::NVC638_CTRL_CMD_GET_UUID
            // Multicast fabric GPU attach / system-wide CC GPU state / sibling CI listing
            | c::NV00FD_CTRL_CMD_ATTACH_GPU
            | c::NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_GPUS_STATE
            | c::NVC637_CTRL_CMD_EXEC_PARTITIONS_GET
    )
}

/// Returns `true` ONLY for `IoctlKind::Custom` RM allocation classes explicitly
/// handled by `NvidiaTranslator::classify_rm_alloc`.
const fn is_implemented_rm_alloc_custom(h_class: u32) -> bool {
    matches!(
        h_class,
        NV01_ROOT_CLIENT
            | NV01_DEVICE_0
            | NV20_SUBDEVICE_0
            | NV_CLASS_DEVICE_MEMORY
            | NV_CLASS_MIG_PARTITION_REF
            | NV_CLASS_IMEX_SESSION
    )
}

/// Returns `true` ONLY for `IoctlKind::Custom` UVM ioctls the flat translator handles.
/// On an ABI-wired proxy the descriptor- and UUID-bearing ones are handled before it
/// (`nvidia/staged.rs`, `nvidia/uvm.rs`); here they fail closed.
const fn is_implemented_uvm_custom(cmd: u32) -> bool {
    use crate::abi::constants as c;
    matches!(
        cmd,
        c::UVM_INITIALIZE | c::UVM_DEINITIALIZE | c::UVM_REGISTER_GPU
    )
}

/// Returns `true` ONLY for audited pointer/FD/UUID-free `IoctlKind::Simple` UVM
/// ioctls; those that create VA ranges or groups also go through the snapshot gate
/// (`is_state_creating_ioctl`).
const fn is_safe_uvm_simple(cmd: u32) -> bool {
    use crate::abi::constants as c;
    // A UUID-bearing ioctl is never Simple in the tables (`UvmHasUuid`); from R595
    // `UVM_UNREGISTER_CHANNEL` carries none.
    matches!(
        cmd,
        c::UVM_PAGEABLE_MEM_ACCESS
            | c::UVM_UNREGISTER_CHANNEL
            | c::UVM_CREATE_RANGE_GROUP
            | c::UVM_SET_RANGE_GROUP
            | c::UVM_CREATE_EXTERNAL_RANGE
            | c::UVM_VALIDATE_VA_RANGE
            | c::UVM_FREE
            | c::UVM_UNSET_PREFERRED_LOCATION
            | c::UVM_ENABLE_READ_DUPLICATION
            | c::UVM_DISABLE_READ_DUPLICATION
            | c::UVM_DESTROY_RANGE_GROUP
    )
}

/// Capability-segmented NVIDIA proxy wrapping [`PassthroughDevice`],
/// [`RmObjectTree`], virtualized GPU/MIG assignments, optional Clang-generated
/// [`DriverAbi`] version tables, and [`SnapshotGate`].
pub struct NvidiaProxy<B: BrokerTransport> {
    passthrough: PassthroughDevice<B>,
    card_pins: Mutex<Vec<BrokerFdId>>,
    assigned_gpus: Vec<AssignedGpu>,
    capabilities: CapabilityMask,
    driver_abi: Option<DriverAbi>,
    filter: CapabilityIoctlFilter,
    object_tree: RwLock<RmObjectTree>,
    gate: SnapshotGate,
    uvm_initialized_with_sharing: AtomicBool,
    /// UVM fds whose sharing mode exists only because the proxy forced it.
    uvm_sharing_added: Mutex<BTreeSet<GuestFd>>,
    /// Broker-side directory holding the host nodes (`/dev`).
    dev_dir: String,
    /// Host device instance per virtual GPU index, as the driver last reported it.
    device_instances: Mutex<BTreeMap<u32, u32>>,
    denied: Mutex<BTreeMap<DeniedCall, u64>>,
    /// Length of the mapping a frontend fd was readied for (gVisor `mmapLength`).
    /// `None` while the call that readies it is in flight.
    mmap_contexts: Mutex<BTreeMap<GuestFd, Option<u64>>>,
    os_desc: Mutex<os_desc::OsDescriptors>,
    /// Guest extents drivers hold pinned.
    pinned: Mutex<PinnedExtentTracker>,
    /// The descriptor each root client was allocated through, which owns it in the driver.
    client_fds: Mutex<BTreeMap<u32, BrokerFdId>>,
    uvm_mappings: Mutex<BTreeMap<u64, (GuestFd, u64)>>,
    next_uvm_mapping_id: AtomicU64,
}

impl<B: BrokerTransport> Drop for NvidiaProxy<B> {
    fn drop(&mut self) {
        if self.role() == crate::passthrough::BrokerRole::Active {
            for fd in self.card_pins.get_mut().unwrap_or_else(|e| e.into_inner()) {
                let _ = self.passthrough.broker().close_fd(*fd);
            }
        }
    }
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    #[cfg(target_os = "linux")]
    pub(crate) fn pin_cards(&mut self, flags: u32) -> Result<(), String> {
        let pins = self.card_pins.get_mut().unwrap_or_else(|e| e.into_inner());
        for gpu in &self.assigned_gpus {
            let path = format!("{}/nvidia{}", self.dev_dir, gpu.host_minor);
            let fd = self
                .passthrough
                .broker()
                .open_device(&path, flags)
                .map_err(|e| format!("does not open {path}: {e}"))?;
            pins.push(fd);
        }
        Ok(())
    }

    pub(crate) fn relinquish_card_pins(&self) {
        self.card_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Construct a new NVIDIA proxy, strictly renumbering assigned host GPUs
    /// from `0..N` in guest-visible minors, device instances, and virtual GPU IDs
    /// (capped at [`NV_MAX_DEVICES`] matching the NVIDIA ioctl wire table limit).
    pub fn new(broker: B, host_gpus: Vec<HostGpuConfig>, capabilities: CapabilityMask) -> Self {
        Self::build(broker, host_gpus, capabilities, None)
    }

    /// Construct a new NVIDIA proxy wired to the Clang-generated [`DriverAbi`]
    /// table for `version` (`550.54.15`–`620.70.10`).
    ///
    /// Enforces generated capability segmentation, version-specific command
    /// allowlists, unbounded debug-control denials, and per-command payload
    /// size caps in addition to GPU/MIG virtualization and TOCTOU isolation.
    pub fn with_driver_version(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        version: DriverVersion,
        allow_unqualified: bool,
    ) -> Result<Self, AbiError> {
        let abi = DriverAbi::for_version(version, allow_unqualified)?;
        Ok(Self::build(broker, host_gpus, capabilities, Some(abi)))
    }

    /// Parse `version_str` (e.g. `"580.196.11"` or `"620.70.10"`) and construct
    /// an ABI-wired [`NvidiaProxy`].
    pub fn with_driver_version_str(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        version_str: &str,
        allow_unqualified: bool,
    ) -> Result<Self, AbiError> {
        let version = DriverVersion::parse(version_str)?;
        Self::with_driver_version(broker, host_gpus, capabilities, version, allow_unqualified)
    }

    /// Construct an NVIDIA proxy wired to a pre-resolved [`DriverAbi`].
    pub fn with_driver_abi(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        driver_abi: DriverAbi,
    ) -> Self {
        Self::build(broker, host_gpus, capabilities, Some(driver_abi))
    }

    fn build(
        broker: B,
        host_gpus: Vec<HostGpuConfig>,
        capabilities: CapabilityMask,
        driver_abi: Option<DriverAbi>,
    ) -> Self {
        let assigned_gpus: Vec<AssignedGpu> = host_gpus
            .into_iter()
            .take(NV_MAX_DEVICES)
            .enumerate()
            .map(|(idx, cfg)| {
                let v_idx = idx as u32;
                AssignedGpu {
                    virtual_index: v_idx,
                    virtual_gpu_id: VIRTUAL_GPU_ID_BASE + v_idx,
                    host_minor: cfg.host_minor,
                    host_gpu_id: cfg.host_gpu_id,
                    pci_domain: cfg.pci_domain,
                    pci_bus: cfg.pci_bus,
                    pci_slot: cfg.pci_slot,
                    pci_function: cfg.pci_function,
                    pci_vendor_id: cfg.pci_vendor_id,
                    pci_device_id: cfg.pci_device_id,
                    model_name: cfg.model_name,
                    driver_version: cfg.driver_version,
                    host_uuid: cfg.uuid,
                    total_vram_bytes: cfg.total_vram_bytes,
                    mig_slice: cfg.mig_slice,
                    guest_uuid: cfg.guest_uuid.unwrap_or(cfg.uuid),
                    guest_pci: cfg.guest_pci,
                }
            })
            .collect();

        let filter = build_nvidia_ioctl_filter();
        Self {
            passthrough: PassthroughDevice::new(broker),
            card_pins: Mutex::new(Vec::new()),
            assigned_gpus,
            capabilities,
            driver_abi,
            filter,
            object_tree: RwLock::new(RmObjectTree::new()),
            gate: SnapshotGate::new(),
            uvm_initialized_with_sharing: AtomicBool::new(false),
            uvm_sharing_added: Mutex::new(BTreeSet::new()),
            dev_dir: "/dev".into(),
            device_instances: Mutex::new(BTreeMap::new()),
            denied: Mutex::new(BTreeMap::new()),
            mmap_contexts: Mutex::new(BTreeMap::new()),
            os_desc: Mutex::new(os_desc::OsDescriptors::default()),
            pinned: Mutex::new(PinnedExtentTracker::new()),
            client_fds: Mutex::new(BTreeMap::new()),
            uvm_mappings: Mutex::new(BTreeMap::new()),
            next_uvm_mapping_id: AtomicU64::new(1),
        }
    }

    /// Open the host nodes under `dir` instead of `/dev` (paths as the broker sees them).
    pub fn with_dev_dir(mut self, dir: impl Into<String>) -> Self {
        self.dev_dir = dir.into();
        self
    }

    /// Length of the mapping `NV_ESC_RM_MAP_MEMORY` (or a mapped `NV01_MEMORY_SYSTEM`
    /// allocation) readied `fd` for, if any.
    pub fn mmap_length(&self, fd: GuestFd) -> Option<u64> {
        let contexts = self.mmap_contexts.lock().unwrap_or_else(|e| e.into_inner());
        contexts.get(&fd).copied().flatten()
    }

    fn client_fd(&self, client: u32) -> Option<BrokerFdId> {
        let fds = self.client_fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.get(&client).copied()
    }

    fn forget_client_fd(&self, client: u32) {
        let mut fds = self.client_fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.remove(&client);
    }

    /// Every call refused so far, with how often.
    pub fn denied_calls(&self) -> Vec<(DeniedCall, u64)> {
        let denied = self.denied.lock().unwrap_or_else(|e| e.into_inner());
        denied.iter().map(|(&k, &n)| (k, n)).collect()
    }

    fn record_denied(&self, call: DeniedCall) {
        let mut denied = self.denied.lock().unwrap_or_else(|e| e.into_inner());
        let full = denied.len() >= MAX_DENIED_KINDS && !denied.contains_key(&call);
        *denied
            .entry(if full { DeniedCall::Other } else { call })
            .or_default() += 1;
    }

    /// Return the resolved generated [`DriverAbi`] if this proxy was configured
    /// with a driver version.
    pub const fn driver_abi(&self) -> Option<DriverAbi> {
        self.driver_abi
    }

    /// Parameter block length of UVM ioctl `cmd` (UVM requests carry no `_IOC_SIZE`).
    pub fn uvm_param_len(&self, cmd: u64) -> Option<usize> {
        if let Some(abi) = self.driver_abi {
            let spec = abi.uvm_ioctl(u32::try_from(cmd).ok()?)?;
            return Some(spec.max_payload as usize);
        }
        match cmd {
            UVM_INITIALIZE => Some(UvmInitializeParams::WIRE_LEN),
            UVM_DEINITIALIZE => Some(0),
            UVM_REGISTER_GPU => Some(16),
            UVM_ALLOC_MANAGED | UVM_FREE_MANAGED => Some(UvmManagedAllocParams::WIRE_LEN),
            _ => None,
        }
    }

    /// Validate a frontend escape against the attached [`DriverAbi`] (if any).
    pub fn check_abi_frontend_ioctl(
        &self,
        nr: u32,
        payload_size: u32,
    ) -> Result<Option<&'static IoctlSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_frontend_ioctl(nr, caps, payload_size).map(Some)
    }

    /// Validate an RM control command against the attached [`DriverAbi`] (if any).
    pub fn check_abi_rm_control(
        &self,
        cmd: u32,
        payload_size: u32,
    ) -> Result<Option<&'static RmControlSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_rm_control(cmd, caps, payload_size).map(Some)
    }

    /// Validate an RM allocation class against the attached [`DriverAbi`] (if any).
    pub fn check_abi_rm_alloc(
        &self,
        class_id: ClassId,
        payload_size: u32,
    ) -> Result<Option<&'static RmAllocSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_rm_alloc(class_id, caps, payload_size).map(Some)
    }

    /// Validate a UVM ioctl against the attached [`DriverAbi`] (if any).
    pub fn check_abi_uvm_ioctl(
        &self,
        cmd: u32,
        payload_size: u32,
    ) -> Result<Option<&'static UvmIoctlSpec>, AbiError> {
        let Some(abi) = self.driver_abi else {
            return Ok(None);
        };
        let caps = capability_mask_to_driver_caps(self.capabilities);
        abi.check_uvm_ioctl(cmd, caps, payload_size).map(Some)
    }

    /// Return the assigned GPUs with guest-visible `virtual_index` strictly `0..N`.
    pub fn assigned_gpus(&self) -> &[AssignedGpu] {
        &self.assigned_gpus
    }

    /// Return the enabled sandbox capability bitmask.
    pub const fn capabilities(&self) -> CapabilityMask {
        self.capabilities
    }

    /// Access the underlying [`PassthroughDevice`].
    pub fn passthrough(&self) -> &PassthroughDevice<B> {
        &self.passthrough
    }

    /// Access the [`SnapshotGate`].
    pub fn gate(&self) -> &SnapshotGate {
        &self.gate
    }

    /// Returns `true` if `/dev/nvidia-uvm` was initialized with multi-process sharing mode.
    pub fn uvm_initialized_with_sharing(&self) -> bool {
        self.uvm_initialized_with_sharing.load(Ordering::Acquire)
    }

    /// Returns `true` if any assigned GPU is a MIG slice.
    pub fn has_mig_assignment(&self) -> bool {
        self.assigned_gpus.iter().any(|g| g.mig_slice.is_some())
    }

    /// Run a read closure against the RM object tree.
    pub fn with_object_tree<R>(&self, f: impl FnOnce(&RmObjectTree) -> R) -> R {
        let guard = self.object_tree.read().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    /// Run a write closure against the RM object tree.
    pub fn with_object_tree_mut<R>(&self, f: impl FnOnce(&mut RmObjectTree) -> R) -> R {
        let mut guard = self.object_tree.write().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    /// Snapshot the current RM object tree.
    pub fn snapshot_object_tree(&self) -> RmObjectTreeSnapshot {
        self.with_object_tree(|t| t.snapshot_state())
    }

    /// Total tracked GPU device VRAM bytes across all RM clients.
    pub fn total_device_vram_bytes(&self) -> u64 {
        self.with_object_tree(|t| t.total_device_vram_bytes())
    }

    /// Combined tracked GPU device VRAM and UVM bytes across all RM clients.
    pub fn tracked_gpu_bytes(&self) -> u64 {
        self.with_object_tree(|t| t.total_tracked_gpu_bytes())
    }

    /// Arm the snapshot gate AFTER all CUDA process locks have succeeded.
    pub fn arm_gate_after_locks(&self, locks_acquired: bool) -> Result<(), NvidiaError> {
        self.gate.arm_after_locks(locks_acquired)
    }

    /// Open the snapshot gate after checkpoint/restore or refusal cleanup.
    pub fn open_gate(&self) {
        self.gate.open();
    }

    /// Trigger an urgent lease-deadline fence across both the snapshot gate and
    /// in-flight broker ioctl tracker.
    pub fn trigger_lease_fence(&self) {
        self.gate.fence();
        self.passthrough.in_flight_tracker().trigger_lease_fence();
    }

    /// Permanently fence the killed sandbox's snapshot gate and in-flight tracker,
    /// then abandon its transport. The gpuio transport interrupts outstanding broker
    /// calls. Clearing a lease or upgrade fence cannot reactivate this proxy.
    pub fn abandon_broker(&self) {
        self.gate.set_fence(true);
        self.passthrough.abandon_broker();
    }

    /// Explicitly clear a previous lease-deadline fence after control-plane confirmation.
    pub fn clear_lease_fence(&self) {
        self.passthrough.in_flight_tracker().clear_fence();
        self.gate.clear_fence();
    }

    /// Check whether this GPU proxy's current state is eligible for GPU checkpointing.
    ///
    /// Inspects the RM object tree (UVM, graphics, video, MIG refs, IMEX,
    /// shareable exports, multicast, misc non-restorable), MIG slice assignment,
    /// open non-savable device FDs, and `/dev/nvidia-uvm` mappings (including any
    /// UVM descriptor whose pre-upgrade mappings are no longer tracked).
    pub fn check_checkpointable(&self) -> Result<(), Vec<NonCheckpointableReason>> {
        let mut blockers = Vec::new();
        if let Err(obj_blockers) = self.with_object_tree(|t| t.check_checkpointable()) {
            blockers.extend(obj_blockers);
        }
        for gpu in &self.assigned_gpus {
            if let Some(mig) = &gpu.mig_slice {
                blockers.push(NonCheckpointableReason::MigSliceAssigned {
                    virtual_gpu_index: gpu.virtual_index,
                    gi_id: mig.gi_id,
                    ci_id: mig.ci_id,
                });
            }
        }
        let mut untracked_uvm_fds = BTreeSet::new();
        for fd in self.passthrough.open_fds() {
            if fd.non_savable {
                blockers.push(NonCheckpointableReason::NonSavableDeviceFd {
                    guest_fd: fd.guest_fd,
                });
            }
            if fd.uvm_mappings_untracked {
                untracked_uvm_fds.insert(fd.guest_fd);
                blockers.push(NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                    guest_fd: fd.guest_fd,
                });
            }
        }
        // Plain CUDA on driver 615.71.09 maps one 2 MiB range per `/dev/nvidia-uvm` descriptor;
        // this check protects an honest process from breaking its own context, not the host from the guest.
        const PLAIN_UVM_MAP_BYTES: u64 = 2 << 20;
        let mut uvm_by_fd: BTreeMap<GuestFd, (usize, u64)> = BTreeMap::new();
        for &(fd, len) in self
            .uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            let entry = uvm_by_fd.entry(fd).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(len);
        }
        for (guest_fd, (count, bytes)) in uvm_by_fd {
            if !untracked_uvm_fds.contains(&guest_fd)
                && !(count == 1 && bytes == PLAIN_UVM_MAP_BYTES)
            {
                blockers.push(NonCheckpointableReason::UvmMappings {
                    guest_fd,
                    count,
                    bytes,
                });
            }
        }
        if blockers.is_empty() {
            Ok(())
        } else {
            Err(blockers)
        }
    }

    pub(crate) fn record_uvm_mapping(&self, fd: GuestFd, len: u64) -> u64 {
        let id = self.next_uvm_mapping_id.fetch_add(1, Ordering::Relaxed);
        self.uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (fd, len));
        id
    }

    pub(crate) fn remove_uvm_mapping(&self, id: u64) {
        self.uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// Open `/dev/nvidiactl` (gated while snapshot gate is armed).
    pub fn open_ctl(&self, flags: u32) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        self.passthrough.open_device_node(
            &format!("{}/nvidiactl", self.dev_dir),
            VirtualDeviceKind::NvidiaCtl,
            255,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open virtual GPU device `/dev/nvidia<virtual_minor>` (strictly `0..N`, gated while armed).
    ///
    /// Translates `virtual_minor` to the assigned `host_minor` inside the broker.
    /// Attempting to open an unassigned minor fails with [`PassthroughError::DeviceNotAssigned`].
    pub fn open_gpu(
        &self,
        virtual_minor: u32,
        flags: u32,
    ) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        let assigned = self
            .assigned_gpus
            .get(virtual_minor as usize)
            .ok_or_else(|| {
                PassthroughError::DeviceNotAssigned(format!("/dev/nvidia{virtual_minor}"))
            })?;
        self.passthrough.open_device_node(
            &format!("{}/nvidia{}", self.dev_dir, assigned.host_minor),
            VirtualDeviceKind::NvidiaGpu { virtual_minor },
            virtual_minor,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open `/dev/nvidia-uvm` (gated while snapshot gate is armed).
    pub fn open_uvm(&self, flags: u32) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        self.passthrough.open_device_node(
            &format!("{}/nvidia-uvm", self.dev_dir),
            VirtualDeviceKind::NvidiaUvm,
            0,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open a MIG capability node `/dev/nvidia-caps/nvidia-cap<cap_minor>` (gated while armed).
    ///
    /// Allowed ONLY when `MIG` capability is enabled AND `cap_minor` matches one
    /// of this sandbox's assigned MIG GI/CI capability minors.
    pub fn open_mig_cap(
        &self,
        cap_minor: u32,
        flags: u32,
    ) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        if !self.capabilities.contains(CapabilityMask::MIG) {
            return Err(PassthroughError::DeviceNotAssigned(format!(
                "/dev/nvidia-caps/nvidia-cap{cap_minor} (MIG capability disabled)"
            )));
        }
        let allowed = self.assigned_gpus.iter().any(|g| {
            g.mig_slice
                .as_ref()
                .is_some_and(|m| m.gi_cap_minor == cap_minor || m.ci_cap_minor == cap_minor)
        });
        if !allowed {
            return Err(PassthroughError::DeviceNotAssigned(format!(
                "/dev/nvidia-caps/nvidia-cap{cap_minor}"
            )));
        }
        let host_path = format!("{}/nvidia-caps/nvidia-cap{cap_minor}", self.dev_dir);
        self.passthrough.open_device_node(
            &host_path,
            VirtualDeviceKind::NvidiaCaps { cap_minor },
            cap_minor,
            self.capabilities,
            flags,
            false,
        )
    }

    /// Open an explicit non-savable custom device descriptor (gated while armed).
    pub fn open_non_savable_device(
        &self,
        host_path: &str,
        kind_id: u32,
        flags: u32,
    ) -> Result<PassthroughFd, PassthroughError> {
        let _gate_guard = self.gate.enter_operation(false, true)?;
        self.passthrough.open_device_node(
            host_path,
            VirtualDeviceKind::Custom {
                kind_id,
                virtual_minor: 0,
            },
            0,
            self.capabilities,
            flags,
            true,
        )
    }

    /// Close a guest GPU FD.
    pub fn close_fd(&self, guest_fd: GuestFd) -> Result<PassthroughFd, PassthroughError> {
        if self.passthrough.role() != crate::passthrough::BrokerRole::Active {
            return Err(PassthroughError::StandbyRoleViolation("close_fd"));
        }
        let _in_flight = self.passthrough.in_flight_tracker().enter()?;
        let closed = self.passthrough.close_fd(guest_fd)?;
        // The driver freed the clients this descriptor owned, and all under them.
        let clients: Vec<u32> = {
            let mut fds = self.client_fds.lock().unwrap_or_else(|e| e.into_inner());
            let owned = fds.iter().filter(|(_, fd)| **fd == closed.broker_fd);
            let clients: Vec<u32> = owned.map(|(c, _)| *c).collect();
            fds.retain(|_, fd| *fd != closed.broker_fd);
            clients
        };
        for client in clients {
            if let Ok(report) = self.with_object_tree_mut(|t| t.free_client(RmClientHandle(client)))
            {
                self.release_os_descriptors(&report);
            }
        }
        self.uvm_sharing_added
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&guest_fd);
        self.mmap_contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&guest_fd);
        Ok(closed)
    }

    /// Free an RM client and return its [`CascadeFreeReport`] for deferred cleanup.
    pub fn free_rm_client(
        &self,
        client: RmClientHandle,
    ) -> Result<CascadeFreeReport, crate::object_tree::ObjectTreeError> {
        let report = self.with_object_tree_mut(|t| t.free_client(client))?;
        self.forget_client_fd(client.0);
        self.release_os_descriptors(&report);
        Ok(report)
    }

    /// Execute an NVIDIA ioctl through the [`SnapshotGate`] and TOCTOU-immune
    /// [`PassthroughDevice::dispatch_ioctl`] pipeline, resolving descriptors embedded in
    /// ioctl structs as [`GuestFd`] numbers ([`identity_fd_table`]).
    pub fn ioctl<M: GuestMemory>(
        &self,
        caller: IoctlCaller,
        guest_fd: GuestFd,
        request: u64,
        guest_param_addr: u64,
        param_len: usize,
        guest_mem: &M,
    ) -> Result<i32, PassthroughError> {
        self.ioctl_with_fds(
            caller,
            guest_fd,
            request,
            guest_param_addr,
            param_len,
            guest_mem,
            &identity_fd_table,
        )
    }

    /// [`Self::ioctl`] with `fds` resolving descriptor numbers embedded in ioctl structs
    /// (`ctl_fd`, `rmCtrlFd`, event and mapping fds) in the calling task's table.
    #[allow(clippy::too_many_arguments)]
    pub fn ioctl_with_fds<M: GuestMemory>(
        &self,
        caller: IoctlCaller,
        guest_fd: GuestFd,
        request: u64,
        guest_param_addr: u64,
        param_len: usize,
        guest_mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32, PassthroughError> {
        if self.passthrough.role() != crate::passthrough::BrokerRole::Active {
            return Err(PassthroughError::StandbyRoleViolation("ioctl"));
        }
        let res = self.ioctl_inner(
            caller,
            guest_fd,
            request,
            guest_param_addr,
            param_len,
            guest_mem,
            fds,
        );
        if self.driver_abi.is_some()
            && let Err(PassthroughError::IoctlDenied { .. }) = res
        {
            match self
                .passthrough
                .lookup_fd(guest_fd)
                .map(|fd| fd.device_kind)
            {
                Some(VirtualDeviceKind::NvidiaUvm) => {
                    self.record_denied(DeniedCall::Uvm(request as u32));
                }
                Some(VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. }) => {
                    let nr = extract_frontend_nr(request).unwrap_or(u32::MAX);
                    self.record_denied(DeniedCall::Frontend(nr));
                }
                _ => {}
            }
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn ioctl_inner<M: GuestMemory>(
        &self,
        caller: IoctlCaller,
        guest_fd: GuestFd,
        request: u64,
        guest_param_addr: u64,
        param_len: usize,
        guest_mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32, PassthroughError> {
        let entry = self.passthrough.lookup_fd(guest_fd);
        let device_kind = entry.as_ref().map(|fd| fd.device_kind);
        let is_uvm_fd = matches!(device_kind, Some(VirtualDeviceKind::NvidiaUvm));
        let is_frontend_fd = matches!(
            device_kind,
            Some(VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. })
        );
        // The driver copies `_IOC_SIZE` bytes, so a different `param_len` would let a block
        // be translated under one layout and executed under another (gVisor `frontendIoctlCmd`).
        let ioc_size = ((request >> 16) & 0x3FFF) as usize;
        if self.driver_abi.is_some() && is_frontend_fd && request > 0xFF && ioc_size != param_len {
            return Err(PassthroughError::ValidationFailed(format!(
                "ioctl 0x{request:x}: _IOC_SIZE {ioc_size} != parameter size {param_len}"
            )));
        }
        if caller == IoctlCaller::Guest
            && is_frontend_fd
            && extract_frontend_nr(request) == Some(crate::abi::constants::NV_ESC_IOCTL_XFER_CMD)
        {
            let (inner, addr, len) =
                self.unwrap_xfer(request, guest_param_addr, param_len, guest_mem)?;
            return self.ioctl_inner(caller, guest_fd, inner, addr, len, guest_mem, fds);
        }

        // Scope CheckpointHelper bypass strictly to RM control commands on
        // non-UVM frontend FDs (both bare `NV_ESC_RM_CONTROL` and Linux
        // `_IOWR('F', NV_ESC_RM_CONTROL, ...)`). `translate_in` further
        // verifies the sub-command is an allowlisted checkpoint control.
        let helper_bypass = caller == IoctlCaller::CheckpointHelper
            && !is_uvm_fd
            && extract_frontend_nr(request) == Some(crate::abi::constants::NV_ESC_RM_CONTROL);
        if caller == IoctlCaller::CheckpointHelper && !helper_bypass {
            return Err(PassthroughError::IoctlDenied {
                request,
                required: CapabilityMask::COMPUTE,
            });
        }
        let creates_state = is_state_creating_ioctl(request, device_kind);
        let _gate_guard = self.gate.enter_operation(helper_bypass, creates_state)?;
        let _in_flight = self.passthrough.in_flight_tracker().enter()?;

        if caller == IoctlCaller::Guest
            && let Some(fd) = &entry
            && let Some(res) =
                self.staged_ioctl(fd, request, guest_param_addr, param_len, guest_mem, fds)
        {
            return res;
        }

        let mut translator = NvidiaTranslator {
            caller,
            proxy: self,
            last_rm_control_cmd: None,
            last_requested_virtual_gpu_id: None,
            pending_alloc: None,
            pending_free: None,
            pending_uvm_alloc: None,
            pending_uvm_free: None,
            pending_uvm_init_flags: None,
        };

        self.passthrough.dispatch_ioctl(
            guest_fd,
            request,
            guest_param_addr,
            param_len,
            guest_mem,
            &mut translator,
        )
    }

    fn find_by_virtual_gpu_id(&self, virtual_gpu_id: u32) -> Option<&AssignedGpu> {
        self.assigned_gpus
            .iter()
            .find(|g| g.virtual_gpu_id == virtual_gpu_id)
    }

    fn find_by_host_gpu_id(&self, host_gpu_id: u32) -> Option<&AssignedGpu> {
        self.assigned_gpus
            .iter()
            .find(|g| g.host_gpu_id == host_gpu_id)
    }
}

fn is_state_creating_ioctl(request: u64, device_kind: Option<VirtualDeviceKind>) -> bool {
    use crate::abi::constants as c;
    let is_frontend_alloc = extract_frontend_nr(request).is_some_and(|nr| {
        matches!(
            nr,
            c::NV_ESC_RM_ALLOC
                | c::NV_ESC_RM_ALLOC_MEMORY
                | c::NV_ESC_RM_ALLOC_CONTEXT_DMA2
                | c::NV_ESC_RM_DUP_OBJECT
                | c::NV_ESC_RM_MAP_MEMORY
                | c::NV_ESC_RM_VID_HEAP_CONTROL
                | c::NV_ESC_ALLOC_OS_EVENT
        )
    });
    let is_uvm_state_creating = matches!(
        request,
        UVM_INITIALIZE | UVM_REGISTER_GPU | UVM_ABI_REGISTER_GPU | UVM_ALLOC_MANAGED
    ) || u32::try_from(request).is_ok_and(|cmd| {
        matches!(
            cmd,
            c::UVM_REGISTER_GPU_VASPACE
                | c::UVM_REGISTER_CHANNEL
                | c::UVM_MAP_EXTERNAL_ALLOCATION
                | c::UVM_MM_INITIALIZE
                | c::UVM_CREATE_RANGE_GROUP
                | c::UVM_SET_RANGE_GROUP
                | c::UVM_CREATE_EXTERNAL_RANGE
                | c::UVM_ALLOC_SEMAPHORE_POOL
                | c::UVM_MAP_DYNAMIC_PARALLELISM_REGION
                | c::UVM_MAP_EXTERNAL_SPARSE
                | c::UVM_ENABLE_PEER_ACCESS
        )
    });
    match device_kind {
        Some(VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. }) => {
            is_frontend_alloc
        }
        Some(VirtualDeviceKind::NvidiaUvm) => is_uvm_state_creating,
        Some(VirtualDeviceKind::NvidiaCaps { .. } | VirtualDeviceKind::Custom { .. }) => false,
        None => is_frontend_alloc || is_uvm_state_creating,
    }
}

fn build_nvidia_ioctl_filter() -> CapabilityIoctlFilter {
    let mut f = CapabilityIoctlFilter::new();
    let compute_or_utility = CapabilityMask::NONE; // Checked per-control in translate_in.
    f.allow(
        NV_ESC_CARD_INFO,
        CapabilityMask::UTILITY,
        IoctlCopyPolicy::READ_WRITE,
    );
    f.allow(
        NV_ESC_CHECK_VERSION_STR,
        CapabilityMask::UTILITY,
        IoctlCopyPolicy::READ_WRITE,
    );
    // WRITE_ONLY: driver reads translated host GPU IDs; never copy host IDs back to guest.
    f.allow(
        NV_ESC_ATTACH_GPUS_TO_FD,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::WRITE_ONLY,
    );
    f.allow(
        NV_ESC_RM_ALLOC,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::READ_WRITE,
    );
    f.allow(
        NV_ESC_RM_FREE,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::READ_WRITE,
    );
    f.allow(
        NV_ESC_RM_CONTROL,
        compute_or_utility,
        IoctlCopyPolicy::READ_WRITE,
    );
    f.allow(
        UVM_INITIALIZE,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::READ_WRITE,
    );
    f.allow(
        UVM_DEINITIALIZE,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::READ_WRITE,
    );
    // WRITE_ONLY: driver reads translated physical host UUID; never copy host UUID back to guest.
    f.allow(
        UVM_REGISTER_GPU,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::WRITE_ONLY,
    );
    f.allow(
        UVM_ALLOC_MANAGED,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::READ_WRITE,
    );
    f.allow(
        UVM_FREE_MANAGED,
        CapabilityMask::COMPUTE,
        IoctlCopyPolicy::READ_WRITE,
    );
    f
}

struct NvidiaTranslator<'a, B: BrokerTransport> {
    caller: IoctlCaller,
    proxy: &'a NvidiaProxy<B>,
    last_rm_control_cmd: Option<u32>,
    last_requested_virtual_gpu_id: Option<u32>,
    pending_alloc: Option<NvRmAllocParams>,
    pending_free: Option<NvRmFreeParams>,
    pending_uvm_alloc: Option<UvmManagedAllocParams>,
    pending_uvm_free: Option<UvmManagedAllocParams>,
    pending_uvm_init_flags: Option<u64>,
}

impl<B: BrokerTransport> NvidiaTranslator<'_, B> {
    fn check_rm_control_capability(
        &self,
        cmd: u32,
        held: CapabilityMask,
        params_size: u32,
    ) -> Result<(), PassthroughError> {
        // CheckpointHelper may ONLY invoke checkpoint control commands, never ordinary guest controls.
        if self.caller == IoctlCaller::CheckpointHelper
            && !matches!(
                cmd,
                NV_CTRL_CMD_CHECKPOINT_LOCK
                    | NV_CTRL_CMD_CHECKPOINT_SAVE
                    | NV_CTRL_CMD_CHECKPOINT_RESTORE
                    | NV_CTRL_CMD_CHECKPOINT_UNLOCK
            )
        {
            return Err(PassthroughError::IoctlDenied {
                request: u64::from(cmd),
                required: CapabilityMask::COMPUTE,
            });
        }

        if let Some(abi) = self.proxy.driver_abi
            && self.caller == IoctlCaller::Guest
        {
            let enabled_caps = capability_mask_to_driver_caps(held);
            let spec = abi
                .check_rm_control(cmd, enabled_caps, params_size)
                .map_err(|e| map_abi_error(u64::from(cmd), e))?;
            // Fail closed on every untranslated `IoctlKind::Custom` RM control
            // (embedded pointers, frontend FDs, register ops, etc.) and on
            // `IoctlKind::Simple` controls that leak unassigned host GPU
            // topology / PIDs / physical UUIDs or accept raw host GPU IDs.
            let supported = match spec.kind {
                IoctlKind::Simple { .. } => !is_untranslated_topology_or_isolation_rm_control(cmd),
                IoctlKind::Custom(_) => false,
            };
            if !supported {
                return Err(PassthroughError::IoctlDenied {
                    request: u64::from(cmd),
                    required: CapabilityMask::NONE,
                });
            }
            return Ok(());
        }

        let required = match cmd {
            NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS
            | NV0000_CTRL_CMD_GPU_GET_PROBED_IDS
            | NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2
            | NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => CapabilityMask::UTILITY,
            NV2080_CTRL_CMD_GPU_GET_PARTITIONS => CapabilityMask::MIG,
            NV2080_CTRL_CMD_GR_GET_INFO => CapabilityMask::GRAPHICS,
            NV0080_CTRL_CMD_BSP_GET_CAPS => CapabilityMask::VIDEO,
            NV_CTRL_CMD_CHECKPOINT_LOCK
            | NV_CTRL_CMD_CHECKPOINT_SAVE
            | NV_CTRL_CMD_CHECKPOINT_RESTORE
            | NV_CTRL_CMD_CHECKPOINT_UNLOCK => {
                if self.caller != IoctlCaller::CheckpointHelper {
                    return Err(PassthroughError::IoctlDenied {
                        request: u64::from(cmd),
                        required: CapabilityMask::COMPUTE,
                    });
                }
                CapabilityMask::COMPUTE
            }
            // Explicitly deny oversized debug dump and unknown RM control commands.
            NV0000_CTRL_CMD_NVD_GET_DUMP => {
                return Err(PassthroughError::IoctlDenied {
                    request: u64::from(cmd),
                    required: CapabilityMask::NONE,
                });
            }
            _ => {
                return Err(PassthroughError::IoctlDenied {
                    request: u64::from(cmd),
                    required: CapabilityMask::NONE,
                });
            }
        };

        if !held.contains(required) {
            return Err(PassthroughError::IoctlDenied {
                request: u64::from(cmd),
                required,
            });
        }
        Ok(())
    }

    fn classify_rm_alloc(&self, p: &NvRmAllocParams) -> Result<RmObjectKind, PassthroughError> {
        use crate::abi::constants as c;

        const TURING_COMPUTE_A_RAW: u32 = c::TURING_COMPUTE_A.raw();
        const AMPERE_COMPUTE_A_RAW: u32 = c::AMPERE_COMPUTE_A.raw();
        const ADA_COMPUTE_A_RAW: u32 = c::ADA_COMPUTE_A.raw();
        const HOPPER_COMPUTE_A_RAW: u32 = c::HOPPER_COMPUTE_A.raw();
        const BLACKWELL_COMPUTE_A_RAW: u32 = c::BLACKWELL_COMPUTE_A.raw();
        const BLACKWELL_COMPUTE_B_RAW: u32 = c::BLACKWELL_COMPUTE_B.raw();

        const FERMI_TWOD_A_RAW: u32 = c::FERMI_TWOD_A.raw();
        const TURING_A_RAW: u32 = c::TURING_A.raw();
        const AMPERE_A_RAW: u32 = c::AMPERE_A.raw();
        const ADA_A_RAW: u32 = c::ADA_A.raw();
        const HOPPER_A_RAW: u32 = c::HOPPER_A.raw();
        const BLACKWELL_A_RAW: u32 = c::BLACKWELL_A.raw();
        const BLACKWELL_B_RAW: u32 = c::BLACKWELL_B.raw();

        const NVC4B0_VIDEO_DECODER_RAW: u32 = c::NVC4B0_VIDEO_DECODER.raw();
        const NVC6B0_VIDEO_DECODER_RAW: u32 = c::NVC6B0_VIDEO_DECODER.raw();
        const NVC7B7_VIDEO_ENCODER_RAW: u32 = c::NVC7B7_VIDEO_ENCODER.raw();
        const NVC9B0_VIDEO_DECODER_RAW: u32 = c::NVC9B0_VIDEO_DECODER.raw();
        const NVC9B7_VIDEO_ENCODER_RAW: u32 = c::NVC9B7_VIDEO_ENCODER.raw();
        const NVC9D1_VIDEO_NVJPG_RAW: u32 = c::NVC9D1_VIDEO_NVJPG.raw();
        const NVC9FA_VIDEO_OFA_RAW: u32 = c::NVC9FA_VIDEO_OFA.raw();

        match p.h_class {
            NV01_ROOT_CLIENT => Ok(RmObjectKind::RootClient),
            NV01_DEVICE_0 => {
                let v_idx = u32::try_from(p.arg0).map_err(|_| {
                    PassthroughError::ValidationFailed(
                        "NV01_DEVICE_0 virtual GPU index exceeds u32".into(),
                    )
                })?;
                if self.proxy.assigned_gpus.get(v_idx as usize).is_none() {
                    return Err(PassthroughError::DeviceNotAssigned(format!(
                        "virtual GPU {v_idx}"
                    )));
                }
                Ok(RmObjectKind::Device {
                    virtual_gpu_index: v_idx,
                })
            }
            NV20_SUBDEVICE_0 => {
                let v_idx = u32::try_from(p.arg0).map_err(|_| {
                    PassthroughError::ValidationFailed(
                        "NV20_SUBDEVICE_0 virtual GPU index exceeds u32".into(),
                    )
                })?;
                if self.proxy.assigned_gpus.get(v_idx as usize).is_none() {
                    return Err(PassthroughError::DeviceNotAssigned(format!(
                        "virtual GPU {v_idx}"
                    )));
                }
                Ok(RmObjectKind::SubDevice {
                    virtual_gpu_index: v_idx,
                })
            }
            // Turing / Ampere / Ada / Hopper / Blackwell compute classes
            // (`NV_CLASS_COMPUTE_CONTEXT` == `AMPERE_COMPUTE_B` = 0xC7C0).
            TURING_COMPUTE_A_RAW
            | AMPERE_COMPUTE_A_RAW
            | NV_CLASS_COMPUTE_CONTEXT
            | ADA_COMPUTE_A_RAW
            | HOPPER_COMPUTE_A_RAW
            | BLACKWELL_COMPUTE_A_RAW
            | BLACKWELL_COMPUTE_B_RAW => Ok(RmObjectKind::ComputeContext),
            NV_CLASS_DEVICE_MEMORY => {
                if p.arg0 > MAX_GPU_ALLOC_BYTES {
                    return Err(PassthroughError::ValidationFailed(format!(
                        "DeviceMemory allocation {} exceeds cap {}",
                        p.arg0, MAX_GPU_ALLOC_BYTES
                    )));
                }
                Ok(RmObjectKind::DeviceMemory { bytes: p.arg0 })
            }
            NV_CLASS_HOST_PINNED_MEMORY => Ok(RmObjectKind::HostPinnedMemory {
                pin_id: PinId(p.arg0),
            }),
            // Graphics 2D/3D classes (`NV_CLASS_GRAPHICS_CONTEXT` == `AMPERE_B` = 0xC797).
            FERMI_TWOD_A_RAW
            | TURING_A_RAW
            | AMPERE_A_RAW
            | NV_CLASS_GRAPHICS_CONTEXT
            | ADA_A_RAW
            | HOPPER_A_RAW
            | BLACKWELL_A_RAW
            | BLACKWELL_B_RAW => {
                if !self.proxy.capabilities.contains(CapabilityMask::GRAPHICS) {
                    return Err(PassthroughError::IoctlDenied {
                        request: u64::from(p.h_class),
                        required: CapabilityMask::GRAPHICS,
                    });
                }
                Ok(RmObjectKind::GraphicsContext)
            }
            // Video decode/encode/NVJPG/OFA classes (`NV_CLASS_VIDEO_CONTEXT` == `NVC7B0_VIDEO_DECODER` = 0xC7B0).
            NVC4B0_VIDEO_DECODER_RAW
            | NVC6B0_VIDEO_DECODER_RAW
            | NV_CLASS_VIDEO_CONTEXT
            | NVC7B7_VIDEO_ENCODER_RAW
            | NVC9B0_VIDEO_DECODER_RAW
            | NVC9B7_VIDEO_ENCODER_RAW
            | NVC9D1_VIDEO_NVJPG_RAW
            | NVC9FA_VIDEO_OFA_RAW => {
                if !self.proxy.capabilities.contains(CapabilityMask::VIDEO) {
                    return Err(PassthroughError::IoctlDenied {
                        request: u64::from(p.h_class),
                        required: CapabilityMask::VIDEO,
                    });
                }
                Ok(RmObjectKind::VideoContext)
            }
            NV_CLASS_MIG_PARTITION_REF => {
                if !self.proxy.capabilities.contains(CapabilityMask::MIG) {
                    return Err(PassthroughError::IoctlDenied {
                        request: u64::from(p.h_class),
                        required: CapabilityMask::MIG,
                    });
                }
                let gi_id = u32::try_from(p.arg0).map_err(|_| {
                    PassthroughError::ValidationFailed("MIG GI ID exceeds u32".into())
                })?;
                let ci_id = u32::try_from(p.arg1).map_err(|_| {
                    PassthroughError::ValidationFailed("MIG CI ID exceeds u32".into())
                })?;
                let matches_assigned = self.proxy.assigned_gpus.iter().any(|g| {
                    g.mig_slice
                        .as_ref()
                        .is_some_and(|m| m.gi_id == gi_id && m.ci_id == ci_id)
                });
                if !matches_assigned {
                    return Err(PassthroughError::DeviceNotAssigned(format!(
                        "MIG slice GI {gi_id}/CI {ci_id}"
                    )));
                }
                Ok(RmObjectKind::MigPartitionRef { gi_id, ci_id })
            }
            NV_CLASS_IMEX_SESSION => Ok(RmObjectKind::ImexSession),
            NV_CLASS_SHAREABLE_EXPORT => Ok(RmObjectKind::ShareableExportHandle),
            NV_CLASS_MULTICAST_OBJECT => Ok(RmObjectKind::MulticastObject),
            other => Ok(RmObjectKind::MiscNonRestorable { class_id: other }),
        }
    }
}

impl<B: BrokerTransport> IoctlTranslator for NvidiaTranslator<'_, B> {
    fn check_allowed(
        &mut self,
        fd: &PassthroughFd,
        request: u64,
        param_len: usize,
    ) -> Result<IoctlCopyPolicy, PassthroughError> {
        if param_len > MAX_IOCTL_PARAM_BYTES {
            return Err(PassthroughError::ParamTooLarge {
                len: param_len,
                max: MAX_IOCTL_PARAM_BYTES,
            });
        }

        if let Some(abi) = self.proxy.driver_abi {
            let enabled_caps = capability_mask_to_driver_caps(fd.capabilities);
            let param_len_u32 =
                u32::try_from(param_len).map_err(|_| PassthroughError::ParamTooLarge {
                    len: param_len,
                    max: MAX_IOCTL_PARAM_BYTES,
                })?;
            return match fd.device_kind {
                VirtualDeviceKind::NvidiaUvm => {
                    let cmd =
                        u32::try_from(request).map_err(|_| PassthroughError::IoctlDenied {
                            request,
                            required: CapabilityMask::NONE,
                        })?;
                    let spec = abi
                        .check_uvm_ioctl(cmd, enabled_caps, param_len_u32)
                        .map_err(|e| map_abi_error(request, e))?;
                    let supported = match spec.kind {
                        IoctlKind::Simple { .. } => is_safe_uvm_simple(cmd),
                        IoctlKind::Custom(_) => is_implemented_uvm_custom(cmd),
                    };
                    if !supported {
                        return Err(PassthroughError::IoctlDenied {
                            request,
                            required: CapabilityMask::NONE,
                        });
                    }
                    if cmd == crate::abi::constants::UVM_REGISTER_GPU {
                        Ok(IoctlCopyPolicy::WRITE_ONLY)
                    } else {
                        Ok(IoctlCopyPolicy::READ_WRITE)
                    }
                }
                VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. } => {
                    let nr = extract_frontend_nr(request).ok_or(PassthroughError::IoctlDenied {
                        request,
                        required: CapabilityMask::NONE,
                    })?;
                    validate_frontend_ioc_size(request, param_len)?;
                    let spec = if nr == crate::abi::constants::NV_ESC_RM_CONTROL {
                        // `NV_ESC_RM_CONTROL` carries an inline `[NvRmControlHeader | payload]`
                        // parameter block (already capped at `MAX_IOCTL_PARAM_BYTES` above);
                        // exact per-command `spec.max_payload` is enforced in `translate_in`.
                        let spec = abi
                            .frontend_ioctl(nr)
                            .ok_or(PassthroughError::IoctlDenied {
                                request,
                                required: CapabilityMask::NONE,
                            })?;
                        if !spec.is_allowed(enabled_caps) {
                            return Err(PassthroughError::IoctlDenied {
                                request,
                                required: driver_caps_to_capability_mask(spec.required_caps),
                            });
                        }
                        spec
                    } else {
                        // Enforces `spec.max_payload` on ALL other frontend escapes including
                        // `NV_ESC_RM_ALLOC` (preventing arbitrary 1 MiB alloc payloads).
                        abi.check_frontend_ioctl(nr, enabled_caps, param_len_u32)
                            .map_err(|e| map_abi_error(request, e))?
                    };
                    let supported = match spec.kind {
                        IoctlKind::Simple { .. } => is_safe_frontend_simple(nr),
                        IoctlKind::Custom(_) => is_implemented_frontend_custom(nr),
                    };
                    if !supported {
                        return Err(PassthroughError::IoctlDenied {
                            request,
                            required: CapabilityMask::NONE,
                        });
                    }
                    if nr == crate::abi::constants::NV_ESC_ATTACH_GPUS_TO_FD {
                        Ok(IoctlCopyPolicy::WRITE_ONLY)
                    } else {
                        Ok(IoctlCopyPolicy::READ_WRITE)
                    }
                }
                VirtualDeviceKind::NvidiaCaps { .. } | VirtualDeviceKind::Custom { .. } => {
                    Err(PassthroughError::ValidationFailed(
                        "NVIDIA ioctl issued on non-frontend/non-UVM descriptor".into(),
                    ))
                }
            };
        }

        // Enforce strict device-kind segregation and normalize frontend escapes
        // consistently via `extract_frontend_nr` so `_IOWR('F', NV_ESC_*, ...)`
        // never slips past filtering or translation.
        let is_uvm_req = matches!(
            request,
            UVM_INITIALIZE
                | UVM_DEINITIALIZE
                | UVM_REGISTER_GPU
                | UVM_ALLOC_MANAGED
                | UVM_FREE_MANAGED
        );
        let normalized_frontend = extract_frontend_nr(request).map(u64::from);
        let is_frontend_req = matches!(
            normalized_frontend,
            Some(
                NV_ESC_CARD_INFO
                    | NV_ESC_CHECK_VERSION_STR
                    | NV_ESC_ATTACH_GPUS_TO_FD
                    | NV_ESC_RM_ALLOC
                    | NV_ESC_RM_FREE
                    | NV_ESC_RM_CONTROL
            )
        );
        match fd.device_kind {
            VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. } => {
                if is_uvm_req {
                    return Err(PassthroughError::ValidationFailed(
                        "UVM ioctl issued on non-UVM descriptor".into(),
                    ));
                }
                let normalized = normalized_frontend.ok_or(PassthroughError::IoctlDenied {
                    request,
                    required: CapabilityMask::NONE,
                })?;
                validate_frontend_ioc_size(request, param_len)?;
                self.proxy.filter.check(normalized, fd.capabilities)
            }
            VirtualDeviceKind::NvidiaUvm => {
                if is_frontend_req {
                    return Err(PassthroughError::ValidationFailed(
                        "NVIDIA frontend ioctl issued on non-frontend descriptor".into(),
                    ));
                }
                self.proxy.filter.check(request, fd.capabilities)
            }
            VirtualDeviceKind::NvidiaCaps { .. } | VirtualDeviceKind::Custom { .. } => {
                Err(PassthroughError::ValidationFailed(
                    "NVIDIA ioctl issued on non-frontend/non-UVM descriptor".into(),
                ))
            }
        }
    }

    fn translate_in(
        &mut self,
        fd: &PassthroughFd,
        request: u64,
        _arena_va: u64,
        param_buf: &mut [u8],
    ) -> Result<(), PassthroughError> {
        match fd.device_kind {
            VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. } => {
                let nr = extract_frontend_nr(request).ok_or(PassthroughError::IoctlDenied {
                    request,
                    required: CapabilityMask::NONE,
                })?;
                match u64::from(nr) {
                    NV_ESC_CARD_INFO => {
                        if param_buf.len() < NV_MAX_DEVICES * NvCardInfoEntry::WIRE_LEN {
                            return Err(PassthroughError::ValidationFailed(
                                "NV_ESC_CARD_INFO buffer smaller than 32 entries".into(),
                            ));
                        }
                        Ok(())
                    }
                    NV_ESC_ATTACH_GPUS_TO_FD => {
                        if !param_buf.len().is_multiple_of(4) || param_buf.is_empty() {
                            return Err(PassthroughError::ValidationFailed(
                                "NV_ESC_ATTACH_GPUS_TO_FD invalid GPU ID array length".into(),
                            ));
                        }
                        // Translate every guest virtual GPU ID to its assigned host GPU ID;
                        // reject any unassigned GPU ID before touching the broker.
                        for chunk in param_buf.as_chunks_mut::<4>().0 {
                            let v_id = u32::from_le_bytes(*chunk);
                            if v_id == NV0000_CTRL_GPU_INVALID_ID || v_id == 0 {
                                continue;
                            }
                            let assigned =
                                self.proxy.find_by_virtual_gpu_id(v_id).ok_or_else(|| {
                                    PassthroughError::DeviceNotAssigned(format!(
                                        "virtual GPU ID 0x{v_id:x}"
                                    ))
                                })?;
                            *chunk = assigned.host_gpu_id.to_le_bytes();
                        }
                        Ok(())
                    }
                    NV_ESC_RM_ALLOC => {
                        let mut params = NvRmAllocParams::decode(param_buf)?;
                        if let Some(abi) = self.proxy.driver_abi {
                            let enabled_caps = capability_mask_to_driver_caps(fd.capabilities);
                            let spec = abi
                                .check_rm_alloc(ClassId::new(params.h_class), enabled_caps, 0)
                                .map_err(|e| map_abi_error(u64::from(params.h_class), e))?;
                            let alloc_supported = match spec.kind {
                                IoctlKind::Simple { .. } => true,
                                IoctlKind::Custom(_) => {
                                    is_implemented_rm_alloc_custom(params.h_class)
                                }
                            };
                            if !alloc_supported {
                                return Err(PassthroughError::IoctlDenied {
                                    request: u64::from(params.h_class),
                                    required: CapabilityMask::NONE,
                                });
                            }
                        }
                        let kind = self.classify_rm_alloc(&params)?;

                        // Pre-validate RM object tree preconditions BEFORE dispatching to the broker.
                        self.proxy.with_object_tree(|tree| match kind {
                            RmObjectKind::RootClient => {
                                if params.h_object_new != params.h_root {
                                    return Err(PassthroughError::ValidationFailed(
                                        "NV01_ROOT_CLIENT requires h_object_new == h_root".into(),
                                    ));
                                }
                                let c = RmClientHandle(params.h_root);
                                if tree.get(c, RmObjectHandle(c.0)).is_some() {
                                    return Err(PassthroughError::ValidationFailed(format!(
                                        "duplicate RM client 0x{:x}",
                                        c.0
                                    )));
                                }
                                Ok(())
                            }
                            other => {
                                let c = RmClientHandle(params.h_root);
                                let parent = RmObjectHandle(params.h_object_parent);
                                let obj = RmObjectHandle(params.h_object_new);
                                if tree.get(c, RmObjectHandle(c.0)).is_none() {
                                    return Err(PassthroughError::ValidationFailed(format!(
                                        "unknown RM client 0x{:x}",
                                        c.0
                                    )));
                                }
                                if tree.get(c, parent).is_none() {
                                    return Err(PassthroughError::ValidationFailed(format!(
                                        "unknown RM parent (0x{:x}, 0x{:x})",
                                        c.0, parent.0
                                    )));
                                }
                                if tree.get(c, obj).is_some() {
                                    return Err(PassthroughError::ValidationFailed(format!(
                                        "duplicate RM object (0x{:x}, 0x{:x})",
                                        c.0, obj.0
                                    )));
                                }
                                let vram = other.device_vram_bytes();
                                if vram > 0
                                    && (tree.total_device_vram_bytes().checked_add(vram).is_none()
                                        || tree.client_vram_bytes(c).checked_add(vram).is_none()
                                        || tree
                                            .total_tracked_gpu_bytes()
                                            .checked_add(vram)
                                            .is_none())
                                {
                                    return Err(PassthroughError::ValidationFailed(
                                        "DeviceMemory allocation overflows VRAM accounting".into(),
                                    ));
                                }
                                Ok(())
                            }
                        })?;

                        // Save original pre-translated params for object tree insertion & arg0 restoration.
                        let orig = params;
                        // Translate virtual GPU index to host minor in arg0 for Device/SubDevice.
                        if let RmObjectKind::Device { virtual_gpu_index }
                        | RmObjectKind::SubDevice { virtual_gpu_index } = kind
                        {
                            let assigned = &self.proxy.assigned_gpus[virtual_gpu_index as usize];
                            params.arg0 = u64::from(assigned.host_minor);
                            param_buf[..NvRmAllocParams::WIRE_LEN]
                                .copy_from_slice(&params.encode());
                        }
                        self.pending_alloc = Some(orig);
                        Ok(())
                    }
                    NV_ESC_RM_FREE => {
                        let params = NvRmFreeParams::decode(param_buf)?;
                        self.pending_free = Some(params);
                        Ok(())
                    }
                    NV_ESC_RM_CONTROL => {
                        let hdr = NvRmControlHeader::decode(param_buf)?;
                        self.check_rm_control_capability(
                            hdr.cmd,
                            fd.capabilities,
                            hdr.params_size,
                        )?;
                        let payload_len = hdr.params_size as usize;
                        if NvRmControlHeader::WIRE_LEN
                            .checked_add(payload_len)
                            .is_none_or(|total| total > param_buf.len())
                        {
                            return Err(PassthroughError::ValidationFailed(
                                "NV_ESC_RM_CONTROL params_size exceeds parameter block".into(),
                            ));
                        }
                        if payload_len > MAX_IOCTL_PARAM_BYTES {
                            return Err(PassthroughError::ParamTooLarge {
                                len: payload_len,
                                max: MAX_IOCTL_PARAM_BYTES,
                            });
                        }

                        let payload = &mut param_buf[NvRmControlHeader::WIRE_LEN
                            ..NvRmControlHeader::WIRE_LEN + payload_len];
                        self.last_rm_control_cmd = Some(hdr.cmd);

                        match hdr.cmd {
                            NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS
                            | NV0000_CTRL_CMD_GPU_GET_PROBED_IDS => {
                                if payload.len() < NV_MAX_DEVICES * 4 {
                                    return Err(PassthroughError::ValidationFailed(
                                        "GPU_GET_ATTACHED_IDS payload too short".into(),
                                    ));
                                }
                            }
                            NV2080_CTRL_CMD_GPU_GET_PARTITIONS
                            | crate::abi::constants::NV2080_CTRL_CMD_GPU_GET_PARTITIONS => {
                                if payload.len() < NvMigPartitionEntry::TOTAL_WIRE_LEN {
                                    return Err(PassthroughError::ValidationFailed(
                                        "GPU_GET_PARTITIONS payload too short".into(),
                                    ));
                                }
                            }
                            NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 => {
                                let mut info = Nv0000GpuIdInfoV2::decode(payload)?;
                                let assigned = self
                                    .proxy
                                    .find_by_virtual_gpu_id(info.gpu_id)
                                    .ok_or_else(|| {
                                        PassthroughError::DeviceNotAssigned(format!(
                                            "GPU ID 0x{:x}",
                                            info.gpu_id
                                        ))
                                    })?;
                                self.last_requested_virtual_gpu_id = Some(assigned.virtual_gpu_id);
                                info.gpu_id = assigned.host_gpu_id;
                                info.encode(payload);
                            }
                            NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID
                            | crate::abi::constants::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => {
                                let mut q = Nv0000GpuUuidParams::decode(payload)?;
                                let assigned = self
                                    .proxy
                                    .find_by_virtual_gpu_id(q.gpu_id)
                                    .ok_or_else(|| {
                                        PassthroughError::DeviceNotAssigned(format!(
                                            "GPU ID 0x{:x}",
                                            q.gpu_id
                                        ))
                                    })?;
                                self.last_requested_virtual_gpu_id = Some(assigned.virtual_gpu_id);
                                q.gpu_id = assigned.host_gpu_id;
                                q.encode(payload);
                            }
                            _ => {}
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
            VirtualDeviceKind::NvidiaUvm => match request {
                UVM_INITIALIZE => {
                    let mut params = UvmInitializeParams::decode(param_buf)?;
                    self.pending_uvm_init_flags = Some(params.flags);
                    // Always force multi-process sharing mode so broker + stub mappings stay decoupled.
                    params.flags |= UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE;
                    param_buf[..UvmInitializeParams::WIRE_LEN].copy_from_slice(&params.encode());
                    Ok(())
                }
                UVM_REGISTER_GPU | UVM_ABI_REGISTER_GPU => {
                    if param_buf.len() < 16 {
                        return Err(PassthroughError::ValidationFailed(
                            "UVM_REGISTER_GPU param too short".into(),
                        ));
                    }
                    // In `UvmRegisterGpuParams` (R550..R620, 40 B), bytes `24..28`
                    // carry `rmCtrlFd: i32`, which `nvidia-uvm` passes to `fget()`
                    // inside the ioctl caller's FD table. Fail closed on truncated
                    // `rmCtrlFd` fields or any non-negative `rmCtrlFd` (only `< 0`
                    // sentinels such as `-1` are permitted until broker-side
                    // struct-embedded FD translation is supported).
                    if param_buf.len() > 24 && param_buf.len() < 28 {
                        return Err(PassthroughError::ValidationFailed(
                            "UVM_REGISTER_GPU truncated rmCtrlFd field".into(),
                        ));
                    }
                    if param_buf.len() >= 28 {
                        let rm_ctrl_fd = i32::from_le_bytes([
                            param_buf[24],
                            param_buf[25],
                            param_buf[26],
                            param_buf[27],
                        ]);
                        if rm_ctrl_fd >= 0 {
                            return Err(PassthroughError::ValidationFailed(format!(
                                "UVM_REGISTER_GPU non-negative rmCtrlFd ({rm_ctrl_fd}) denied fail-closed"
                            )));
                        }
                    }
                    let mut uuid_bytes = [0u8; 16];
                    uuid_bytes.copy_from_slice(&param_buf[0..16]);
                    let requested = GpuUuid(uuid_bytes);
                    // Accept ONLY guest-visible UUID (never raw physical host_uuid for MIG slices).
                    let assigned = self
                        .proxy
                        .assigned_gpus
                        .iter()
                        .find(|g| g.visible_uuid() == requested)
                        .ok_or_else(|| {
                            PassthroughError::DeviceNotAssigned(format!("GPU UUID {requested}"))
                        })?;
                    // Translate guest-visible UUID to physical host UUID for host driver.
                    param_buf[0..16].copy_from_slice(assigned.host_uuid.as_bytes());
                    Ok(())
                }
                UVM_ALLOC_MANAGED => {
                    let params = UvmManagedAllocParams::decode(param_buf)?;
                    if params.bytes == 0 || params.bytes > MAX_GPU_ALLOC_BYTES {
                        return Err(PassthroughError::ValidationFailed(format!(
                            "UVM_ALLOC_MANAGED invalid allocation size {}",
                            params.bytes
                        )));
                    }
                    if params.h_object == params.h_client {
                        return Err(PassthroughError::ValidationFailed(
                            "UVM_ALLOC_MANAGED h_object must differ from h_client".into(),
                        ));
                    }
                    self.proxy.with_object_tree(|tree| {
                        let c = RmClientHandle(params.h_client);
                        let o = RmObjectHandle(params.h_object);
                        if tree.get(c, o).is_some() {
                            return Err(PassthroughError::ValidationFailed(format!(
                                "duplicate UVM object (0x{:x}, 0x{:x})",
                                c.0, o.0
                            )));
                        }
                        if tree.total_uvm_bytes().checked_add(params.bytes).is_none()
                            || tree.client_uvm_bytes(c).checked_add(params.bytes).is_none()
                            || tree
                                .total_tracked_gpu_bytes()
                                .checked_add(params.bytes)
                                .is_none()
                        {
                            return Err(PassthroughError::ValidationFailed(
                                "UVM allocation overflows GPU memory accounting".into(),
                            ));
                        }
                        Ok(())
                    })?;
                    self.pending_uvm_alloc = Some(params);
                    Ok(())
                }
                UVM_FREE_MANAGED => {
                    let params = UvmManagedAllocParams::decode(param_buf)?;
                    self.pending_uvm_free = Some(params);
                    Ok(())
                }
                _ => Ok(()),
            },
            VirtualDeviceKind::NvidiaCaps { .. } | VirtualDeviceKind::Custom { .. } => {
                Err(PassthroughError::ValidationFailed(
                    "NVIDIA ioctl issued on non-frontend/non-UVM descriptor".into(),
                ))
            }
        }
    }

    fn translate_out(
        &mut self,
        fd: &PassthroughFd,
        request: u64,
        ioctl_ret: i32,
        param_buf: &mut [u8],
    ) -> Result<(), PassthroughError> {
        if ioctl_ret < 0 {
            return Ok(());
        }

        match fd.device_kind {
            VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. } => {
                let nr = extract_frontend_nr(request).ok_or(PassthroughError::IoctlDenied {
                    request,
                    required: CapabilityMask::NONE,
                })?;
                match u64::from(nr) {
                    NV_ESC_CARD_INFO => {
                        // Decode host driver's card table and emit ONLY assigned GPUs,
                        // strictly renumbered `0..N` in slot position, minor, and virtual GPU ID.
                        let mut host_entries = Vec::new();
                        for i in 0..NV_MAX_DEVICES {
                            let off = i * NvCardInfoEntry::WIRE_LEN;
                            let entry = NvCardInfoEntry::decode(
                                &param_buf[off..off + NvCardInfoEntry::WIRE_LEN],
                            )?;
                            if entry.valid != 0 {
                                host_entries.push(entry);
                            }
                        }

                        // Clear entire output buffer so unassigned GPUs leave zero residual bytes.
                        param_buf.fill(0);
                        for assigned in self.proxy.assigned_gpus.iter().take(NV_MAX_DEVICES) {
                            let matched = host_entries.iter().find(|e| {
                                e.gpu_id == assigned.host_gpu_id
                                    || e.minor_number == assigned.host_minor
                            });
                            let filtered = NvCardInfoEntry {
                                valid: 1,
                                pci_domain: matched.map_or(assigned.pci_domain, |m| m.pci_domain),
                                pci_bus: matched.map_or(assigned.pci_bus, |m| m.pci_bus),
                                pci_slot: matched.map_or(assigned.pci_slot, |m| m.pci_slot),
                                pci_function: matched
                                    .map_or(assigned.pci_function, |m| m.pci_function),
                                pci_vendor_id: assigned.pci_vendor_id,
                                pci_device_id: assigned.pci_device_id,
                                gpu_id: assigned.virtual_gpu_id,
                                minor_number: assigned.virtual_index,
                                flags: matched.map_or(0, |m| m.flags),
                            };
                            let off = (assigned.virtual_index as usize) * NvCardInfoEntry::WIRE_LEN;
                            filtered.encode(&mut param_buf[off..off + NvCardInfoEntry::WIRE_LEN]);
                        }
                        Ok(())
                    }
                    NV_ESC_RM_ALLOC => {
                        if let Some(orig) = self.pending_alloc.take() {
                            let mut out_params = NvRmAllocParams::decode(param_buf)?;
                            let kind = self.classify_rm_alloc(&orig)?;
                            // Always reverse-translate arg0 back to virtual_gpu_index so host_minor
                            // NEVER leaks back into guest memory!
                            if matches!(
                                kind,
                                RmObjectKind::Device { .. } | RmObjectKind::SubDevice { .. }
                            ) {
                                out_params.arg0 = orig.arg0;
                                param_buf[..NvRmAllocParams::WIRE_LEN]
                                    .copy_from_slice(&out_params.encode());
                            }
                            if out_params.status == 0 {
                                self.proxy.with_object_tree_mut(|tree| match kind {
                                    RmObjectKind::RootClient => tree
                                        .create_client(RmClientHandle(orig.h_root))
                                        .map(|_| ())
                                        .map_err(|e| {
                                            PassthroughError::ValidationFailed(e.to_string())
                                        }),
                                    other => tree
                                        .alloc_object(
                                            RmClientHandle(orig.h_root),
                                            RmObjectHandle(orig.h_object_parent),
                                            RmObjectHandle(orig.h_object_new),
                                            other,
                                        )
                                        .map(|_| ())
                                        .map_err(|e| {
                                            PassthroughError::ValidationFailed(e.to_string())
                                        }),
                                })?;
                            }
                        }
                        Ok(())
                    }
                    NV_ESC_RM_FREE => {
                        if let Some(orig) = self.pending_free.take() {
                            let out_params = NvRmFreeParams::decode(param_buf)?;
                            if out_params.status == 0 {
                                self.proxy.with_object_tree_mut(|tree| {
                                    let c = RmClientHandle(orig.h_root);
                                    let o = RmObjectHandle(orig.h_object_old);
                                    let res = if o.0 == c.0 {
                                        tree.free_client(c)
                                    } else {
                                        tree.free_object(c, o)
                                    };
                                    res.map(|_| ()).map_err(|e| {
                                        PassthroughError::ValidationFailed(e.to_string())
                                    })
                                })?;
                            }
                        }
                        Ok(())
                    }
                    NV_ESC_RM_CONTROL => {
                        let hdr = NvRmControlHeader::decode(param_buf)?;
                        let payload_len = hdr.params_size as usize;
                        let payload_end = NvRmControlHeader::WIRE_LEN
                            .checked_add(payload_len)
                            .filter(|&end| end <= param_buf.len())
                            .ok_or_else(|| {
                                PassthroughError::ValidationFailed(
                                    "NV_ESC_RM_CONTROL response params_size exceeds parameter block"
                                        .into(),
                                )
                            })?;
                        let payload = &mut param_buf[NvRmControlHeader::WIRE_LEN..payload_end];
                        match self.last_rm_control_cmd {
                            Some(
                                cmd @ (NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS
                                | NV0000_CTRL_CMD_GPU_GET_PROBED_IDS),
                            ) => {
                                if payload.len() < NV_MAX_DEVICES * 4 {
                                    return Err(PassthroughError::ValidationFailed(
                                        "GPU_GET_ATTACHED_IDS payload too short".into(),
                                    ));
                                }
                                // Collect host GPU IDs reported by driver, keep ONLY assigned GPUs,
                                // and emit their virtual GPU IDs strictly in `0..N` order.
                                let mut host_present = BTreeSet::new();
                                for i in 0..NV_MAX_DEVICES {
                                    let id = u32::from_le_bytes(
                                        payload[i * 4..i * 4 + 4].try_into().unwrap(),
                                    );
                                    if id != NV0000_CTRL_GPU_INVALID_ID {
                                        host_present.insert(id);
                                    }
                                }

                                // Fill entire gpuIds array with INVALID_ID first.
                                for i in 0..NV_MAX_DEVICES {
                                    payload[i * 4..i * 4 + 4]
                                        .copy_from_slice(&NV0000_CTRL_GPU_INVALID_ID.to_le_bytes());
                                }
                                let mut out_slot = 0usize;
                                for assigned in &self.proxy.assigned_gpus {
                                    if host_present.contains(&assigned.host_gpu_id)
                                        && out_slot < NV_MAX_DEVICES
                                    {
                                        payload[out_slot * 4..out_slot * 4 + 4].copy_from_slice(
                                            &assigned.virtual_gpu_id.to_le_bytes(),
                                        );
                                        out_slot += 1;
                                    }
                                }
                                // Scrub any trailing `excludedGpuIds` / `gpuFlags` tail on
                                // `GET_PROBED_IDS` so excluded host GPUs never leak.
                                if cmd == NV0000_CTRL_CMD_GPU_GET_PROBED_IDS
                                    && payload.len() > NV_MAX_DEVICES * 4
                                {
                                    let excl_start = NV_MAX_DEVICES * 4;
                                    let excl_end = (NV_MAX_DEVICES * 8).min(payload.len());
                                    payload[excl_start..].fill(0);
                                    for chunk in
                                        payload[excl_start..excl_end].as_chunks_mut::<4>().0
                                    {
                                        *chunk = NV0000_CTRL_GPU_INVALID_ID.to_le_bytes();
                                    }
                                }
                            }
                            Some(NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2) => {
                                let mut info = Nv0000GpuIdInfoV2::decode(payload)?;
                                let assigned = self
                                    .last_requested_virtual_gpu_id
                                    .and_then(|vid| self.proxy.find_by_virtual_gpu_id(vid))
                                    .or_else(|| self.proxy.find_by_host_gpu_id(info.gpu_id))
                                    .ok_or_else(|| {
                                        PassthroughError::DeviceNotAssigned(format!(
                                            "host GPU ID 0x{:x}",
                                            info.gpu_id
                                        ))
                                    })?;
                                // Strictly renumber device_instance to `virtual_index` (`0..N`)!
                                info.gpu_id = assigned.virtual_gpu_id;
                                info.device_instance = assigned.virtual_index;
                                info.sub_device_instance = 0;
                                info.mig_enabled = u8::from(assigned.mig_slice.is_some());
                                info.encode(payload);
                            }
                            Some(
                                NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID
                                | crate::abi::constants::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
                            ) => {
                                let mut q = Nv0000GpuUuidParams::decode(payload)?;
                                let assigned = self
                                    .last_requested_virtual_gpu_id
                                    .and_then(|vid| self.proxy.find_by_virtual_gpu_id(vid))
                                    .or_else(|| self.proxy.find_by_host_gpu_id(q.gpu_id))
                                    .ok_or_else(|| {
                                        PassthroughError::DeviceNotAssigned(format!(
                                            "host GPU ID 0x{:x}",
                                            q.gpu_id
                                        ))
                                    })?;
                                q.gpu_id = assigned.virtual_gpu_id;
                                // Expose MIG slice UUID when in MIG mode, otherwise physical GPU UUID.
                                q.uuid = assigned.visible_uuid();
                                q.encode(payload);
                                // Zero any trailing bytes (e.g., ASCII UUID buffer on real 268 B ABI struct)
                                // so raw physical host UUID strings never leak back to MIG tenants.
                                if payload.len() > Nv0000GpuUuidParams::WIRE_LEN {
                                    payload[Nv0000GpuUuidParams::WIRE_LEN..].fill(0);
                                }
                            }
                            Some(
                                NV2080_CTRL_CMD_GPU_GET_PARTITIONS
                                | crate::abi::constants::NV2080_CTRL_CMD_GPU_GET_PARTITIONS,
                            ) => {
                                if payload.len() < NvMigPartitionEntry::TOTAL_WIRE_LEN {
                                    return Err(PassthroughError::ValidationFailed(
                                        "GPU_GET_PARTITIONS payload too short".into(),
                                    ));
                                }
                                // Filter returned MIG partitions strictly to this sandbox's assigned slice(s).
                                let mut allowed_entries = Vec::new();
                                for assigned in &self.proxy.assigned_gpus {
                                    if let Some(mig) = &assigned.mig_slice {
                                        allowed_entries.push(NvMigPartitionEntry {
                                            valid: 1,
                                            gi_id: mig.gi_id,
                                            ci_id: mig.ci_id,
                                            uuid: mig.mig_uuid,
                                        });
                                    }
                                }
                                payload.fill(0);
                                let written =
                                    allowed_entries.len().min(NvMigPartitionEntry::MAX_ENTRIES);
                                payload[0..4].copy_from_slice(&(written as u32).to_le_bytes());
                                for (idx, entry) in allowed_entries.iter().take(written).enumerate()
                                {
                                    let off = 4 + idx * NvMigPartitionEntry::WIRE_LEN;
                                    entry.encode(
                                        &mut payload[off..off + NvMigPartitionEntry::WIRE_LEN],
                                    );
                                }
                            }
                            _ => {}
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
            VirtualDeviceKind::NvidiaUvm => match request {
                UVM_INITIALIZE => {
                    let mut params = UvmInitializeParams::decode(param_buf)?;
                    if params.rm_status == 0
                        && (params.flags & UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE) != 0
                    {
                        self.proxy
                            .uvm_initialized_with_sharing
                            .store(true, Ordering::Release);
                    }
                    // gVisor `uvm.go` `uvmInitialize`: expose the forced flag only if the
                    // guest asked for it, and remember that it was added.
                    if let Some(orig) = self.pending_uvm_init_flags.take() {
                        let added = orig & UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE == 0;
                        if params.rm_status == 0 {
                            let mut set = self
                                .proxy
                                .uvm_sharing_added
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if added {
                                set.insert(fd.guest_fd);
                            } else {
                                set.remove(&fd.guest_fd);
                            }
                        }
                        if added {
                            params.flags &= !UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE;
                            param_buf[..UvmInitializeParams::WIRE_LEN]
                                .copy_from_slice(&params.encode());
                        }
                    }
                    Ok(())
                }
                UVM_ALLOC_MANAGED => {
                    if let Some(orig) = self.pending_uvm_alloc.take() {
                        let out = UvmManagedAllocParams::decode(param_buf)?;
                        if out.rm_status == 0 {
                            self.proxy.with_object_tree_mut(|tree| {
                                let c = RmClientHandle(orig.h_client);
                                let root = RmObjectHandle(orig.h_client);
                                if tree.get(c, root).is_none() {
                                    tree.create_client(c).map_err(|e| {
                                        PassthroughError::ValidationFailed(e.to_string())
                                    })?;
                                }
                                tree.alloc_object(
                                    c,
                                    root,
                                    RmObjectHandle(orig.h_object),
                                    RmObjectKind::UvmAllocation { bytes: orig.bytes },
                                )
                                .map(|_| ())
                                .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))
                            })?;
                        }
                    }
                    Ok(())
                }
                UVM_FREE_MANAGED => {
                    if let Some(orig) = self.pending_uvm_free.take() {
                        let out = UvmManagedAllocParams::decode(param_buf)?;
                        if out.rm_status == 0 {
                            self.proxy.with_object_tree_mut(|tree| {
                                tree.free_object(
                                    RmClientHandle(orig.h_client),
                                    RmObjectHandle(orig.h_object),
                                )
                                .map(|_| ())
                                .map_err(|e| PassthroughError::ValidationFailed(e.to_string()))
                            })?;
                        }
                    }
                    Ok(())
                }
                _ => Ok(()),
            },
            VirtualDeviceKind::NvidiaCaps { .. } | VirtualDeviceKind::Custom { .. } => {
                Err(PassthroughError::ValidationFailed(
                    "NVIDIA ioctl issued on non-frontend/non-UVM descriptor".into(),
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic Mock NVIDIA Broker (for end-to-end testing without host GPUs)
// ---------------------------------------------------------------------------

/// [`MockNvidiaBroker`] notification state: a sequence bumped per injected event and a
/// closed flag set when the mock is dropped.
#[derive(Default)]
struct MockPollNotify {
    state: Mutex<(u64, bool)>,
    cv: Condvar,
}

impl MockPollNotify {
    fn update(&self, f: impl FnOnce(&mut (u64, bool))) {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.cv.notify_all();
    }
}

struct MockPollNotifier {
    shared: Arc<MockPollNotify>,
    seen: u64,
}

impl PollNotifier for MockPollNotifier {
    fn wait(&mut self) -> bool {
        let guard = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self
            .shared
            .cv
            .wait_while(guard, |(seq, closed)| *seq == self.seen && !*closed)
            .unwrap_or_else(|e| e.into_inner());
        self.seen = guard.0;
        !guard.1
    }
}

/// Recorded audit entry of one ioctl received by [`MockNvidiaBroker`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordedBrokerIoctl {
    pub broker_fd: BrokerFdId,
    pub request: u64,
    pub arena_offset: u64,
    pub input_bytes: Vec<u8>,
}

/// Optional validator hook invoked inside [`MockNvidiaBroker::ioctl`] on the
/// exact bytes received by the simulated host driver (used for TOCTOU auditing).
pub type DriverByteAuditHook = std::sync::Arc<dyn Fn(u64, &[u8]) -> bool + Send + Sync>;

/// Deterministic mock device broker & NVIDIA host driver implementing [`BrokerTransport`].
pub struct MockNvidiaBroker {
    arena_base: u64,
    arena_capacity: usize,
    host_gpus: Vec<HostGpuConfig>,
    host_mig_slices: Vec<(u32, MigSliceAssignment)>,
    next_fd: AtomicU32,
    next_map_id: AtomicU64,
    open_fds: RwLock<BTreeMap<BrokerFdId, String>>,
    transient_maps: RwLock<BTreeMap<TransientMapId, (ExtentRun, Prot)>>,
    poll_latches: Mutex<BTreeMap<BrokerFdId, u32>>,
    poll_notify: Option<Arc<MockPollNotify>>,
    poll_notifier_taken: AtomicBool,
    ioctl_log: Mutex<Vec<RecordedBrokerIoctl>>,
    record_log: AtomicBool,
    audit_hook: RwLock<Option<DriverByteAuditHook>>,
    audit_violations: AtomicU64,
    ioctl_delay: RwLock<Option<Duration>>,
    last_uvm_init_flags: AtomicU64,
    checkpoint_helper_calls: AtomicU64,
}

impl MockNvidiaBroker {
    /// Create a mock broker simulating a host machine with `host_gpus`.
    pub fn new(host_gpus: Vec<HostGpuConfig>) -> Self {
        let mut host_mig_slices = Vec::new();
        for g in &host_gpus {
            if let Some(m) = &g.mig_slice {
                host_mig_slices.push((g.host_gpu_id, m.clone()));
            }
        }
        Self {
            arena_base: 0x0000_7F00_0000_0000,
            arena_capacity: 4 * 1024 * 1024, // 4 MiB arena
            host_gpus,
            host_mig_slices,
            next_fd: AtomicU32::new(10),
            next_map_id: AtomicU64::new(1),
            open_fds: RwLock::new(BTreeMap::new()),
            transient_maps: RwLock::new(BTreeMap::new()),
            poll_latches: Mutex::new(BTreeMap::new()),
            poll_notify: Some(Arc::default()),
            poll_notifier_taken: AtomicBool::new(false),
            ioctl_log: Mutex::new(Vec::new()),
            record_log: AtomicBool::new(true),
            audit_hook: RwLock::new(None),
            audit_violations: AtomicU64::new(0),
            ioctl_delay: RwLock::new(None),
            last_uvm_init_flags: AtomicU64::new(0),
            checkpoint_helper_calls: AtomicU64::new(0),
        }
    }

    /// Disable poll-readiness notifications on this mock transport.
    #[must_use]
    pub fn without_poll_notifier(mut self) -> Self {
        self.poll_notify = None;
        self
    }

    /// Add additional MIG slices visible to the host driver (e.g. belonging to another tenant).
    pub fn add_host_mig_slice(&mut self, host_gpu_id: u32, slice: MigSliceAssignment) {
        self.host_mig_slices.push((host_gpu_id, slice));
    }

    /// Enable or disable full ioctl log recording (disable during high-volume stress loops).
    pub fn set_record_log(&self, enabled: bool) {
        self.record_log.store(enabled, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn insert_open_fd(&self, fd: BrokerFdId, path: impl Into<String>) {
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fd, path.into());
    }

    /// Install a driver-side byte audit hook; any `false` return increments `audit_violations()`.
    pub fn set_audit_hook(&self, hook: DriverByteAuditHook) {
        *self.audit_hook.write().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Configure an artificial delay inside `ioctl()` (e.g. to simulate blocking driver calls).
    pub fn set_ioctl_delay(&self, delay: Option<Duration>) {
        *self.ioctl_delay.write().unwrap_or_else(|e| e.into_inner()) = delay;
    }

    /// Number of driver-side byte audit violations observed.
    pub fn audit_violations(&self) -> u64 {
        self.audit_violations.load(Ordering::Acquire)
    }

    /// Last flags value received by the host driver on `UVM_INITIALIZE`.
    pub fn last_uvm_init_flags(&self) -> u64 {
        self.last_uvm_init_flags.load(Ordering::Acquire)
    }

    /// Number of checkpoint helper control calls processed by the host driver.
    pub fn checkpoint_helper_calls(&self) -> u64 {
        self.checkpoint_helper_calls.load(Ordering::Acquire)
    }

    /// Snapshot of all recorded ioctls received by the host driver.
    pub fn recorded_ioctls(&self) -> Vec<RecordedBrokerIoctl> {
        self.ioctl_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Number of currently open broker FDs.
    pub fn open_fd_count(&self) -> usize {
        self.open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Number of currently active transient mirror mappings.
    pub fn active_transient_map_count(&self) -> usize {
        self.transient_maps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Inject a simulated edge-triggered poll event onto `fd`, then notify like the broker.
    pub fn inject_poll_event(&self, fd: BrokerFdId, events: u32) {
        *self
            .poll_latches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(fd)
            .or_insert(0) |= events;
        if let Some(notify) = &self.poll_notify {
            notify.update(|(seq, _)| *seq += 1);
        }
    }
}

impl Drop for MockNvidiaBroker {
    fn drop(&mut self) {
        if let Some(notify) = &self.poll_notify {
            notify.update(|(_, closed)| *closed = true);
        }
    }
}

impl BrokerTransport for MockNvidiaBroker {
    fn open_device(&self, path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let fd = BrokerFdId(self.next_fd.fetch_add(1, Ordering::Relaxed));
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fd, path.to_owned());
        Ok(fd)
    }

    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fd)
            .ok_or(PassthroughError::UnknownBrokerFd(fd))?;
        self.poll_latches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&fd);
        Ok(())
    }

    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        let is_uvm_fd = {
            let fds = self.open_fds.read().unwrap_or_else(|e| e.into_inner());
            let Some(path) = fds.get(&fd) else {
                return Err(PassthroughError::UnknownBrokerFd(fd));
            };
            path == "/dev/nvidia-uvm"
        };

        if let Some(delay) = *self.ioctl_delay.read().unwrap_or_else(|e| e.into_inner()) {
            std::thread::sleep(delay);
        }

        if let Some(hook) = self
            .audit_hook
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && !hook(request, param_buf)
        {
            self.audit_violations.fetch_add(1, Ordering::AcqRel);
        }

        if self.record_log.load(Ordering::Acquire) {
            self.ioctl_log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(RecordedBrokerIoctl {
                    broker_fd: fd,
                    request,
                    arena_offset,
                    input_bytes: param_buf.to_vec(),
                });
        }

        let dispatch_req = if is_uvm_fd {
            request
        } else {
            extract_frontend_nr(request).map_or(request, u64::from)
        };

        match dispatch_req {
            NV_ESC_CARD_INFO => {
                // Host driver returns ALL host GPUs (proxy MUST filter unassigned ones!).
                param_buf.fill(0);
                for (i, g) in self.host_gpus.iter().take(NV_MAX_DEVICES).enumerate() {
                    let entry = NvCardInfoEntry {
                        valid: 1,
                        pci_domain: g.pci_domain,
                        pci_bus: g.pci_bus,
                        pci_slot: g.pci_slot,
                        pci_function: g.pci_function,
                        pci_vendor_id: g.pci_vendor_id,
                        pci_device_id: g.pci_device_id,
                        gpu_id: g.host_gpu_id,
                        minor_number: g.host_minor,
                        flags: 0,
                    };
                    let off = i * NvCardInfoEntry::WIRE_LEN;
                    entry.encode(&mut param_buf[off..off + NvCardInfoEntry::WIRE_LEN]);
                }
                Ok(0)
            }
            NV_ESC_RM_ALLOC => {
                let mut params = NvRmAllocParams::decode(param_buf)?;
                params.status = 0;
                param_buf[..NvRmAllocParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            NV_ESC_RM_FREE => {
                let mut params = NvRmFreeParams::decode(param_buf)?;
                params.status = 0;
                param_buf[..NvRmFreeParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            NV_ESC_RM_CONTROL => {
                let mut hdr = NvRmControlHeader::decode(param_buf)?;
                let payload_len = hdr.params_size as usize;
                let payload_end = NvRmControlHeader::WIRE_LEN
                    .checked_add(payload_len)
                    .filter(|&end| end <= param_buf.len())
                    .ok_or_else(|| {
                        PassthroughError::ValidationFailed(
                            "mock driver: NV_ESC_RM_CONTROL params_size exceeds parameter block"
                                .into(),
                        )
                    })?;
                let payload = &mut param_buf[NvRmControlHeader::WIRE_LEN..payload_end];
                match hdr.cmd {
                    NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS | NV0000_CTRL_CMD_GPU_GET_PROBED_IDS => {
                        if payload.len() < NV_MAX_DEVICES * 4 {
                            return Err(PassthroughError::ValidationFailed(
                                "mock driver: GPU_GET_ATTACHED_IDS payload too short".into(),
                            ));
                        }
                        for i in 0..NV_MAX_DEVICES {
                            payload[i * 4..i * 4 + 4]
                                .copy_from_slice(&NV0000_CTRL_GPU_INVALID_ID.to_le_bytes());
                        }
                        for (i, g) in self.host_gpus.iter().take(NV_MAX_DEVICES).enumerate() {
                            payload[i * 4..i * 4 + 4].copy_from_slice(&g.host_gpu_id.to_le_bytes());
                        }
                        hdr.status = 0;
                    }
                    NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 => {
                        let mut info = Nv0000GpuIdInfoV2::decode(payload)?;
                        if let Some(g) =
                            self.host_gpus.iter().find(|g| g.host_gpu_id == info.gpu_id)
                        {
                            info.device_instance = g.host_minor;
                            info.sub_device_instance = 0;
                            info.pci_domain = g.pci_domain;
                            info.pci_bus = g.pci_bus;
                            info.pci_slot = g.pci_slot;
                            info.pci_function = g.pci_function;
                            info.pci_vendor_id = g.pci_vendor_id;
                            info.pci_device_id = g.pci_device_id;
                            info.mig_enabled = u8::from(g.mig_slice.is_some());
                            info.encode(payload);
                            hdr.status = 0;
                        } else {
                            hdr.status = 1;
                        }
                    }
                    NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID
                    | crate::abi::constants::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => {
                        let mut q = Nv0000GpuUuidParams::decode(payload)?;
                        if let Some(g) = self.host_gpus.iter().find(|g| g.host_gpu_id == q.gpu_id) {
                            q.uuid = g.uuid;
                            q.encode(payload);
                            hdr.status = 0;
                        } else {
                            hdr.status = 1;
                        }
                    }
                    NV2080_CTRL_CMD_GPU_GET_PARTITIONS
                    | crate::abi::constants::NV2080_CTRL_CMD_GPU_GET_PARTITIONS => {
                        if payload.len() < NvMigPartitionEntry::TOTAL_WIRE_LEN {
                            return Err(PassthroughError::ValidationFailed(
                                "mock driver: GPU_GET_PARTITIONS payload too short".into(),
                            ));
                        }
                        // Host driver returns ALL host MIG slices across all tenants;
                        // the proxy must filter strictly to this sandbox's slice!
                        payload.fill(0);
                        let count = self
                            .host_mig_slices
                            .len()
                            .min(NvMigPartitionEntry::MAX_ENTRIES);
                        payload[0..4].copy_from_slice(&(count as u32).to_le_bytes());
                        for (idx, (_, slice)) in self.host_mig_slices.iter().take(count).enumerate()
                        {
                            let entry = NvMigPartitionEntry {
                                valid: 1,
                                gi_id: slice.gi_id,
                                ci_id: slice.ci_id,
                                uuid: slice.mig_uuid,
                            };
                            let off = 4 + idx * NvMigPartitionEntry::WIRE_LEN;
                            entry.encode(&mut payload[off..off + NvMigPartitionEntry::WIRE_LEN]);
                        }
                        hdr.status = 0;
                    }
                    NV_CTRL_CMD_CHECKPOINT_LOCK
                    | NV_CTRL_CMD_CHECKPOINT_SAVE
                    | NV_CTRL_CMD_CHECKPOINT_RESTORE
                    | NV_CTRL_CMD_CHECKPOINT_UNLOCK => {
                        self.checkpoint_helper_calls.fetch_add(1, Ordering::AcqRel);
                        hdr.status = 0;
                    }
                    _ => {
                        hdr.status = 0;
                    }
                }
                hdr.encode(&mut param_buf[..NvRmControlHeader::WIRE_LEN]);
                Ok(0)
            }
            UVM_INITIALIZE => {
                let mut params = UvmInitializeParams::decode(param_buf)?;
                self.last_uvm_init_flags
                    .store(params.flags, Ordering::Release);
                params.rm_status = 0;
                param_buf[..UvmInitializeParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            UVM_ALLOC_MANAGED | UVM_FREE_MANAGED => {
                let mut params = UvmManagedAllocParams::decode(param_buf)?;
                params.rm_status = 0;
                param_buf[..UvmManagedAllocParams::WIRE_LEN].copy_from_slice(&params.encode());
                Ok(0)
            }
            _ => Ok(0),
        }
    }

    fn import_fd(&self, external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        let fd = BrokerFdId(self.next_fd.fetch_add(1, Ordering::Relaxed));
        self.open_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(fd, format!("imported:{external_fd}"));
        Ok(fd)
    }

    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        Ok(10_000 + fd.0)
    }

    #[cfg(all(test, unix))]
    fn export_device_fd(&self, fd: BrokerFdId) -> Result<std::os::fd::OwnedFd, PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        std::os::unix::net::UnixStream::pair()
            .map(|(a, _)| a.into())
            .map_err(|e| PassthroughError::BrokerErrno {
                op: "export_device_fd",
                errno: e.raw_os_error().unwrap_or(5),
            })
    }

    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        let id = TransientMapId(self.next_map_id.fetch_add(1, Ordering::Relaxed));
        self.transient_maps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (extent, prot));
        Ok(TransientMapping {
            id,
            broker_va: 0x0000_7F80_0000_0000u64.wrapping_add(id.0 * 0x0010_0000),
            len: extent.len,
        })
    }

    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.transient_maps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
            .ok_or_else(|| {
                PassthroughError::InvalidArgument(format!("unknown transient map {}", id.0))
            })?;
        Ok(())
    }

    fn arm_poll(&self, fd: BrokerFdId, _events: u32) -> Result<(), PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        self.poll_latches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(fd)
            .or_insert(0);
        Ok(())
    }

    fn poll_notifier(&self) -> Result<Option<Box<dyn PollNotifier>>, PassthroughError> {
        let Some(shared) = self.poll_notify.clone() else {
            return Ok(None);
        };
        if self.poll_notifier_taken.swap(true, Ordering::AcqRel) {
            return Err(PassthroughError::InvalidArgument(
                "poll notifier already taken".into(),
            ));
        }
        let seen = shared.state.lock().unwrap_or_else(|e| e.into_inner()).0;
        Ok(Some(Box::new(MockPollNotifier { shared, seen })))
    }

    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        if !self
            .open_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fd)
        {
            return Err(PassthroughError::UnknownBrokerFd(fd));
        }
        let mut latches = self.poll_latches.lock().unwrap_or_else(|e| e.into_inner());
        let val = latches.get(&fd).copied().unwrap_or(0);
        latches.insert(fd, 0);
        Ok(val)
    }

    fn arena_base(&self) -> u64 {
        self.arena_base
    }

    fn arena_capacity(&self) -> usize {
        self.arena_capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_gate_refuses_arm_before_locks() {
        let gate = SnapshotGate::new();
        assert_eq!(
            gate.arm_after_locks(false),
            Err(NvidiaError::GateArmedBeforeLocks)
        );
        assert_eq!(gate.state(), GateState::Open);

        gate.arm_after_locks(true).unwrap();
        assert_eq!(gate.state(), GateState::Armed);
        // Checkpoint helper passes cleanly while armed.
        gate.check_or_wait(IoctlCaller::CheckpointHelper, true)
            .unwrap();
        gate.open();
        assert_eq!(gate.state(), GateState::Open);
    }

    #[test]
    fn uvm_mmap_tracking_distinguishes_plain_from_managed() {
        let proxy = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![]),
            vec![],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let fd1 = GuestFd(105);
        let fd2 = GuestFd(106);

        let plain1 = proxy.record_uvm_mapping(fd1, 2 << 20);
        let plain2 = proxy.record_uvm_mapping(fd2, 2 << 20);
        assert!(proxy.check_checkpointable().is_ok());

        let managed = proxy.record_uvm_mapping(fd1, 64 << 20);
        let blockers = proxy.check_checkpointable().unwrap_err();
        assert_eq!(
            blockers,
            vec![NonCheckpointableReason::UvmMappings {
                guest_fd: fd1,
                count: 2,
                bytes: 66 << 20,
            }]
        );
        assert_eq!(
            blockers[0].to_string(),
            format!("UVM descriptor 105 has 2 mappings, {} bytes", 66u64 << 20)
        );

        proxy.remove_uvm_mapping(managed);
        assert!(proxy.check_checkpointable().is_ok());

        proxy.remove_uvm_mapping(plain1);
        proxy.remove_uvm_mapping(plain2);
        assert!(proxy.check_checkpointable().is_ok());

        let half1 = proxy.record_uvm_mapping(fd1, 1 << 20);
        let half2 = proxy.record_uvm_mapping(fd1, 1 << 20);
        assert_eq!(
            proxy.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappings {
                guest_fd: fd1,
                count: 2,
                bytes: 2 << 20,
            }]
        );
        proxy.remove_uvm_mapping(half1);
        assert_eq!(
            proxy.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappings {
                guest_fd: fd1,
                count: 1,
                bytes: 1 << 20,
            }]
        );
        assert_eq!(
            proxy.check_checkpointable().unwrap_err()[0].to_string(),
            format!("UVM descriptor 105 has 1 mapping, {} bytes", 1u64 << 20)
        );
        proxy.remove_uvm_mapping(half2);
        assert!(proxy.check_checkpointable().is_ok());
    }

    #[test]
    fn upgrade_round_trip_preserves_uvm_mapping_checkpointability() {
        use crate::passthrough::BrokerRole;

        let round_trip = |proxy: &NvidiaProxy<MockNvidiaBroker>| {
            let state = proxy.export_upgrade_state().unwrap();
            let wire = state.encode().unwrap();
            let decoded = NvidiaUpgradeState::decode(&wire).unwrap();
            let next = NvidiaProxy::from_upgrade_state(
                MockNvidiaBroker::new(vec![]),
                decoded,
                BrokerRole::Active,
            )
            .unwrap();
            for fd in next.passthrough().open_fds() {
                next.passthrough()
                    .broker()
                    .open_fds
                    .write()
                    .unwrap()
                    .insert(fd.broker_fd, "/dev/nvidia-uvm".into());
            }
            next
        };

        // 1. Open UVM descriptor with no mapping stays checkpointable across upgrade.
        let p_none = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![]),
            vec![],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let _uvm_none = p_none.open_uvm(0).unwrap();
        assert!(p_none.check_checkpointable().is_ok());
        let p_none_after = round_trip(&p_none);
        assert!(p_none_after.check_checkpointable().is_ok());

        // 2. One plain 2 MiB mapping exports cleanly, refuses on the new proxy until the
        //    UVM descriptor is closed, survives a second upgrade, and allows a fresh UVM fd.
        let p_plain = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![]),
            vec![],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let uvm_plain = p_plain.open_uvm(0).unwrap();
        p_plain.record_uvm_mapping(uvm_plain.guest_fd, 2 << 20);
        assert!(p_plain.check_checkpointable().is_ok());

        let p_plain_after = round_trip(&p_plain);
        assert_eq!(
            p_plain_after.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                guest_fd: uvm_plain.guest_fd,
            }]
        );
        let p_plain_chained = round_trip(&p_plain_after);
        assert_eq!(
            p_plain_chained.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                guest_fd: uvm_plain.guest_fd,
            }]
        );
        p_plain_chained.close_fd(uvm_plain.guest_fd).unwrap();
        assert!(p_plain_chained.check_checkpointable().is_ok());
        let fresh_uvm = p_plain_chained.open_uvm(0).unwrap();
        p_plain_chained.record_uvm_mapping(fresh_uvm.guest_fd, 2 << 20);
        assert!(p_plain_chained.check_checkpointable().is_ok());

        // 3. Plain + managed mapping refuses before upgrade and must still refuse after upgrade.
        let p_managed = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![]),
            vec![],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let uvm_managed = p_managed.open_uvm(0).unwrap();
        p_managed.record_uvm_mapping(uvm_managed.guest_fd, 2 << 20);
        p_managed.record_uvm_mapping(uvm_managed.guest_fd, 64 << 20);
        assert!(matches!(
            p_managed.check_checkpointable().unwrap_err().as_slice(),
            [NonCheckpointableReason::UvmMappings {
                count: 2,
                bytes,
                ..
            }] if *bytes == (66 << 20)
        ));

        let p_managed_after = round_trip(&p_managed);
        assert_eq!(
            p_managed_after.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                guest_fd: uvm_managed.guest_fd,
            }]
        );
        p_managed_after.close_fd(uvm_managed.guest_fd).unwrap();
        assert!(p_managed_after.check_checkpointable().is_ok());

        // 4. Two open UVM descriptors, only one mapped: only the mapped one is marked;
        //    closing the other keeps refusing; closing the marked one clears refusal and
        //    leaves the other tracked exactly.
        let p_two = NvidiaProxy::new(
            MockNvidiaBroker::new(vec![]),
            vec![],
            CapabilityMask::DEFAULT_COMPUTE,
        );
        let uvm_mapped = p_two.open_uvm(0).unwrap();
        let uvm_unmapped = p_two.open_uvm(0).unwrap();
        p_two.record_uvm_mapping(uvm_mapped.guest_fd, 2 << 20);
        assert!(p_two.check_checkpointable().is_ok());

        let p_two_close_other = round_trip(&p_two);
        assert_eq!(
            p_two_close_other.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                guest_fd: uvm_mapped.guest_fd,
            }]
        );
        p_two_close_other.close_fd(uvm_unmapped.guest_fd).unwrap();
        assert_eq!(
            p_two_close_other.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                guest_fd: uvm_mapped.guest_fd,
            }]
        );
        p_two_close_other.close_fd(uvm_mapped.guest_fd).unwrap();
        assert!(p_two_close_other.check_checkpointable().is_ok());

        let p_two_keep_other = round_trip(&p_two);
        p_two_keep_other.close_fd(uvm_mapped.guest_fd).unwrap();
        assert!(p_two_keep_other.check_checkpointable().is_ok());
        let plain = p_two_keep_other.record_uvm_mapping(uvm_unmapped.guest_fd, 2 << 20);
        assert!(p_two_keep_other.check_checkpointable().is_ok());
        let managed = p_two_keep_other.record_uvm_mapping(uvm_unmapped.guest_fd, 64 << 20);
        assert_eq!(
            p_two_keep_other.check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappings {
                guest_fd: uvm_unmapped.guest_fd,
                count: 2,
                bytes: 66 << 20,
            }]
        );
        p_two_keep_other.remove_uvm_mapping(managed);
        assert!(p_two_keep_other.check_checkpointable().is_ok());
        p_two_keep_other.remove_uvm_mapping(plain);
        assert!(p_two_keep_other.check_checkpointable().is_ok());
    }
}
