//! NVIDIA ioctl translator implementing [`IoctlTranslator`] for frontend and
//! UVM escape validation, virtualization renumbering, and RM object tracking.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use crate::abi::{ClassId, IoctlKind};
use crate::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use crate::passthrough::{
    BrokerTransport, CapabilityMask, IoctlCopyPolicy, IoctlTranslator, MAX_IOCTL_PARAM_BYTES,
    PassthroughError, PassthroughFd, VirtualDeviceKind,
};
use crate::pinned::PinId;

use super::NvidiaProxy;
use super::policy::{
    UVM_ABI_REGISTER_GPU, capability_mask_to_driver_caps, driver_caps_to_capability_mask,
    extract_frontend_nr, is_implemented_frontend_custom, is_implemented_rm_alloc_custom,
    is_implemented_uvm_custom, is_safe_frontend_simple, is_safe_uvm_simple,
    is_untranslated_topology_or_isolation_rm_control, map_abi_error, validate_frontend_ioc_size,
};
use super::types::{
    GpuUuid, IoctlCaller, MAX_GPU_ALLOC_BYTES, NV_CLASS_COMPUTE_CONTEXT, NV_CLASS_DEVICE_MEMORY,
    NV_CLASS_GRAPHICS_CONTEXT, NV_CLASS_HOST_PINNED_MEMORY, NV_CLASS_IMEX_SESSION,
    NV_CLASS_MIG_PARTITION_REF, NV_CLASS_MULTICAST_OBJECT, NV_CLASS_SHAREABLE_EXPORT,
    NV_CLASS_VIDEO_CONTEXT, NV_CTRL_CMD_CHECKPOINT_LOCK, NV_CTRL_CMD_CHECKPOINT_RESTORE,
    NV_CTRL_CMD_CHECKPOINT_SAVE, NV_CTRL_CMD_CHECKPOINT_UNLOCK, NV_ESC_ATTACH_GPUS_TO_FD,
    NV_ESC_CARD_INFO, NV_ESC_CHECK_VERSION_STR, NV_ESC_RM_ALLOC, NV_ESC_RM_CONTROL, NV_ESC_RM_FREE,
    NV_MAX_DEVICES, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
    NV0000_CTRL_CMD_GPU_GET_PROBED_IDS, NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
    NV0000_CTRL_CMD_NVD_GET_DUMP, NV0000_CTRL_GPU_INVALID_ID, NV01_DEVICE_0, NV01_ROOT_CLIENT,
    NV20_SUBDEVICE_0, NV0080_CTRL_CMD_BSP_GET_CAPS, NV2080_CTRL_CMD_GPU_GET_PARTITIONS,
    NV2080_CTRL_CMD_GR_GET_INFO, Nv0000GpuIdInfoV2, Nv0000GpuUuidParams, NvCardInfoEntry,
    NvMigPartitionEntry, NvRmAllocParams, NvRmControlHeader, NvRmFreeParams, UVM_ALLOC_MANAGED,
    UVM_DEINITIALIZE, UVM_FREE_MANAGED, UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE, UVM_INITIALIZE,
    UVM_REGISTER_GPU, UvmInitializeParams, UvmManagedAllocParams,
};

pub(super) struct NvidiaTranslator<'a, B: BrokerTransport> {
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

impl<'a, B: BrokerTransport> NvidiaTranslator<'a, B> {
    pub(super) fn new(caller: IoctlCaller, proxy: &'a NvidiaProxy<B>) -> Self {
        Self {
            caller,
            proxy,
            last_rm_control_cmd: None,
            last_requested_virtual_gpu_id: None,
            pending_alloc: None,
            pending_free: None,
            pending_uvm_alloc: None,
            pending_uvm_free: None,
            pending_uvm_init_flags: None,
        }
    }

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
