//! NVIDIA ioctl capability mapping, allowlist policy predicates, and filter
//! construction.

use crate::abi::{AbiError, DriverCapabilities};
use crate::passthrough::{
    CapabilityIoctlFilter, CapabilityMask, IoctlCopyPolicy, PassthroughError, VirtualDeviceKind,
};

use super::types::{
    NV_CLASS_DEVICE_MEMORY, NV_CLASS_IMEX_SESSION, NV_CLASS_MIG_PARTITION_REF,
    NV_ESC_ATTACH_GPUS_TO_FD, NV_ESC_CARD_INFO, NV_ESC_CHECK_VERSION_STR, NV_ESC_RM_ALLOC,
    NV_ESC_RM_CONTROL, NV_ESC_RM_FREE, NV01_DEVICE_0, NV01_ROOT_CLIENT, NV20_SUBDEVICE_0,
    UVM_ALLOC_MANAGED, UVM_DEINITIALIZE, UVM_FREE_MANAGED, UVM_INITIALIZE, UVM_REGISTER_GPU,
};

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

pub(super) fn map_abi_error(request: u64, err: AbiError) -> PassthroughError {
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
pub(super) const UVM_ABI_REGISTER_GPU: u64 = crate::abi::constants::UVM_REGISTER_GPU as u64;

/// Extracts the NVIDIA frontend escape number (`IOC_NR`) from either a bare escape
/// code or a 32-bit Linux `_IOC`-encoded request using `NV_IOCTL_MAGIC` (`'F'`).
pub(super) fn extract_frontend_nr(request: u64) -> Option<u32> {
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
pub(super) fn validate_frontend_ioc_size(
    request: u64,
    param_len: usize,
) -> Result<(), PassthroughError> {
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
pub(super) const fn is_implemented_frontend_custom(nr: u32) -> bool {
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
pub(super) const fn is_safe_frontend_simple(nr: u32) -> bool {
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
pub(super) const fn is_untranslated_topology_or_isolation_rm_control(cmd: u32) -> bool {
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
pub(super) const fn is_implemented_rm_alloc_custom(h_class: u32) -> bool {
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
pub(super) const fn is_implemented_uvm_custom(cmd: u32) -> bool {
    use crate::abi::constants as c;
    matches!(
        cmd,
        c::UVM_INITIALIZE | c::UVM_DEINITIALIZE | c::UVM_REGISTER_GPU
    )
}

/// Returns `true` ONLY for audited pointer/FD/UUID-free `IoctlKind::Simple` UVM
/// ioctls; those that create VA ranges or groups also go through the snapshot gate
/// (`is_state_creating_ioctl`).
pub(super) const fn is_safe_uvm_simple(cmd: u32) -> bool {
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

pub(super) fn is_state_creating_ioctl(
    request: u64,
    device_kind: Option<VirtualDeviceKind>,
) -> bool {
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

pub(super) fn build_nvidia_ioctl_filter() -> CapabilityIoctlFilter {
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
