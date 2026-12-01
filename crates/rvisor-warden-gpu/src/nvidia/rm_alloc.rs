//! Real-layout `NV_ESC_RM_ALLOC` (`NVOS21` / `NVOS64`) and `NV_ESC_RM_FREE`.
//!
//! Ported from gVisor `pkg/sentry/devices/nvproxy` `frontend.go` (`rmAlloc`,
//! `fixupHClass`, `rmAllocSimple`, `rmAllocNoParams`, `rmAllocRootClient`,
//! `rmAllocEventOSEvent`, `rmAllocMemoryVirtual`, `rmAllocChannel*`,
//! `rmAllocChannelGroup*`, `rmAllocContextShare*`, `rmFree`) and `frontend_unsafe.go`
//! (`rmAllocInvoke`). The class selects the parameter struct; its size is the active
//! ABI table's `sizeof`, and the driver only ever sees the proxy's private copy.
//! The driver is the authority on handles: the object tree follows its status.

use core::mem::offset_of;

use crate::abi::constants as c;
use crate::abi::structs::{
    Nv0005AllocParameters, Nv0080AllocParameters, Nv83deAllocParameters, Nv2080AllocParameters,
    NvChannelAllocParams, NvChannelAllocParamsV570, NvChannelAllocParamsV615,
    NvChannelGroupAllocationParameters, NvChannelGroupAllocationParametersV615,
    NvChannelGroupAllocationParametersV620, NvCtxshareAllocationParameters,
    NvCtxshareAllocationParametersV620, NvMemoryAllocationParams, NvMemoryVirtualAllocationParams,
    NvVaspaceAllocationParameters, NvVaspaceAllocationParametersV580, Nvc637AllocationParameters,
    Nvc638AllocationParameters, Nvos00Parameters, Nvos21Parameters, Nvos64Parameters, RsAccessMask,
};
use crate::abi::{ClassId, DriverAbi, HandlerKind, IoctlKind, RmAllocSpec};
use crate::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use crate::passthrough::{
    BrokerTransport, FdPatch, GuestFdTable, GuestMemory, PassthroughError, PassthroughFd,
    StagedBlock, StagedIoctl, staged_nested_offset,
};

use super::staged::{FdClass, Result, abi_err, exact_frontend_len, invalid, read_guest, read_u64};
use super::{MAX_GPU_ALLOC_BYTES, NvidiaProxy, capability_mask_to_driver_caps, map_abi_error};

fn read_u32(buf: &[u8], off: usize) -> u32 {
    read_u64(buf, off) as u32
}

/// The fields `NVOS21_PARAMETERS` and `NVOS64_PARAMETERS` share, with their offsets.
struct AllocHeader {
    root: u32,
    parent: u32,
    class: u32,
    params: u64,
    rights: u64,
    flags: u32,
    new_off: usize,
    params_off: usize,
    rights_off: usize,
    status_off: usize,
}

impl AllocHeader {
    fn parse(primary: &[u8]) -> Result<Self> {
        if primary.len() == Nvos64Parameters::SIZE {
            let p = Nvos64Parameters::from_bytes(primary).map_err(abi_err)?;
            Ok(Self {
                root: p.h_root.0,
                parent: p.h_object_parent.0,
                class: p.h_class,
                params: p.p_alloc_parms.0,
                rights: p.p_rights_requested.0,
                flags: p.flags,
                new_off: offset_of!(Nvos64Parameters, h_object_new),
                params_off: offset_of!(Nvos64Parameters, p_alloc_parms),
                rights_off: offset_of!(Nvos64Parameters, p_rights_requested),
                status_off: offset_of!(Nvos64Parameters, status),
            })
        } else {
            let p = Nvos21Parameters::from_bytes(primary).map_err(abi_err)?;
            Ok(Self {
                root: p.h_root.0,
                parent: p.h_object_parent.0,
                class: p.h_class,
                params: p.p_alloc_parms.0,
                rights: 0,
                flags: 0,
                new_off: offset_of!(Nvos21Parameters, h_object_new),
                params_off: offset_of!(Nvos21Parameters, p_alloc_parms),
                rights_off: 0,
                status_off: offset_of!(Nvos21Parameters, status),
            })
        }
    }
}

/// Handle fields of an allocation struct that the new object depends on besides its
/// parent, for the layout the active ABI table names; `None` when no generated layout
/// matches the table (drift).
fn dependency_fields(spec: &RmAllocSpec) -> Option<&'static [usize]> {
    macro_rules! layout {
        ($t:ty $(, $f:ident)*) => {
            if spec.struct_name() == Some(<$t>::C_NAME) && spec.max_payload as usize == <$t>::SIZE {
                const FIELDS: &[usize] = &[$(offset_of!($t, $f)),*];
                return Some(FIELDS);
            }
        };
    }
    match spec.kind {
        IoctlKind::Custom(HandlerKind::RmAllocChannelGpfifo) => {
            layout!(NvChannelAllocParams, h_va_space, h_context_share);
            layout!(NvChannelAllocParamsV570, h_va_space, h_context_share);
            layout!(NvChannelAllocParamsV615, h_va_space, h_context_share);
        }
        IoctlKind::Custom(HandlerKind::RmAllocChannelGroup) => {
            layout!(NvChannelGroupAllocationParameters, h_va_space);
            layout!(NvChannelGroupAllocationParametersV615, h_va_space);
            layout!(NvChannelGroupAllocationParametersV620, h_va_space);
        }
        IoctlKind::Custom(HandlerKind::RmAllocContextShare) => {
            layout!(NvCtxshareAllocationParameters, h_va_space);
            layout!(NvCtxshareAllocationParametersV620, h_va_space);
        }
        IoctlKind::Custom(HandlerKind::RmAllocVaspace) => {
            layout!(NvVaspaceAllocationParameters);
            layout!(NvVaspaceAllocationParametersV580);
        }
        IoctlKind::Custom(HandlerKind::RmAllocMemoryParams) => {
            layout!(NvMemoryAllocationParams);
        }
        IoctlKind::Custom(HandlerKind::RmAllocDevice) => layout!(Nv0080AllocParameters),
        IoctlKind::Custom(HandlerKind::RmAllocSubdevice) => layout!(Nv2080AllocParameters),
        IoctlKind::Custom(HandlerKind::RmAllocRootClient) => {
            if spec.struct_name().is_none() && spec.max_payload == 4 {
                return Some(&[]);
            }
        }
        IoctlKind::Simple { size } if size == spec.max_payload => {
            layout!(NvMemoryVirtualAllocationParams, h_va_space);
            // gVisor `rmAllocSMDebuggerSession`.
            layout!(Nv83deAllocParameters, h_class3d_object);
            return Some(&[]);
        }
        _ => {}
    }
    None
}

/// Classes `cuda-checkpoint` tears down and rebuilds with the CUDA context.
fn is_compute_plumbing(class: ClassId) -> bool {
    [
        c::FERMI_VASPACE_A,
        c::FERMI_CONTEXT_SHARE_A,
        c::KEPLER_CHANNEL_GROUP_A,
        c::TURING_CHANNEL_GPFIFO_A,
        c::AMPERE_CHANNEL_GPFIFO_A,
        c::HOPPER_CHANNEL_GPFIFO_A,
        c::BLACKWELL_CHANNEL_GPFIFO_A,
        c::BLACKWELL_CHANNEL_GPFIFO_B,
        c::TURING_COMPUTE_A,
        c::AMPERE_COMPUTE_A,
        c::AMPERE_COMPUTE_B,
        c::ADA_COMPUTE_A,
        c::HOPPER_COMPUTE_A,
        c::BLACKWELL_COMPUTE_A,
        c::BLACKWELL_COMPUTE_B,
        c::TURING_DMA_COPY_A,
        c::AMPERE_DMA_COPY_A,
        c::AMPERE_DMA_COPY_B,
        c::HOPPER_DMA_COPY_A,
        c::BLACKWELL_DMA_COPY_A,
        c::BLACKWELL_DMA_COPY_B,
        c::VOLTA_USERMODE_A,
        c::TURING_USERMODE_A,
        c::HOPPER_USERMODE_A,
        c::BLACKWELL_USERMODE_A,
        c::GF100_SUBDEVICE_MASTER,
        c::RM_USER_SHARED_DATA,
    ]
    .contains(&class)
}

/// What a successful allocation adds to the object tree.
enum Tracked {
    Client,
    Object(RmObjectKind),
    /// `NV_MEMORY_ALLOCATION_PARAMS` classes: `vram` says whether `size` counts as VRAM.
    Memory {
        vram: bool,
    },
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    /// Real-layout `NV_ESC_RM_ALLOC`. gVisor `frontend.go` `rmAlloc`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn rm_alloc<M: GuestMemory>(
        &self,
        abi: DriverAbi,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        if len != Nvos21Parameters::SIZE && len != Nvos64Parameters::SIZE {
            return Err(invalid(format!("NV_ESC_RM_ALLOC: parameter size {len}")));
        }
        exact_frontend_len(request, len, len)?;
        let primary = read_guest(mem, addr, len)?;
        let h = AllocHeader::parse(&primary)?;
        let caps = capability_mask_to_driver_caps(fd.capabilities);
        // With this flag the driver takes `paramsSize` as the length of a serialized blob
        // in the class-sized buffer (`serverDeserializeAllocDown`); userspace never sets it.
        if h.flags & c::NVOS64_FLAGS_FINN_SERIALIZED != 0 {
            self.record_denied(super::DeniedCall::Alloc(h.class));
            return self.alloc_status(addr, mem, &primary, &h, c::NV_ERR_INVALID_ARGUMENT);
        }

        // `NV01_EVENT` is not allocatable: the class is the one in its parameters
        // (`_fixupAllocParams`). Read once; the handler reuses these bytes.
        let (class, event_params) = if h.class == c::NV01_EVENT {
            if h.params == 0 {
                return Err(invalid("NV01_EVENT needs pAllocParms".into()));
            }
            let nested = read_guest(mem, h.params, Nv0005AllocParameters::SIZE)?;
            let class = Nv0005AllocParameters::from_bytes(&nested)
                .map_err(abi_err)?
                .h_class;
            (class, Some(nested))
        } else {
            (h.class, None)
        };
        // Named class denials regardless of capabilities:
        // - AMPERE_SMC_MONITOR_SESSION (0xc640): NVC640_ALLOCATION_PARAMETERS.capDescriptor takes a
        //   host capability fd for card-wide SMC/MIG monitoring across partitions; absent from gVisor.
        // - NV04_DISPLAY_COMMON (0x0073): display hardware control object; refused natively on
        //   headless L40S; gVisor gates to graphics only.
        if class == c::AMPERE_SMC_MONITOR_SESSION || class == c::NV04_DISPLAY_COMMON.raw() {
            return self.deny_alloc(addr, mem, &primary, &h, class);
        }
        // The driver sizes the parameters by class and ignores `paramsSize`
        // (`rmapiParamsCopyInit`; gVisor `rmAllocSimpleParams`), so it is not checked.
        let spec = match abi.check_rm_alloc(ClassId::new(class), caps, 0) {
            Ok(spec) => spec,
            Err(e) => {
                return match map_abi_error(u64::from(class), e) {
                    PassthroughError::IoctlDenied { .. } => {
                        self.deny_alloc(addr, mem, &primary, &h, class)
                    }
                    e => Err(e),
                };
            }
        };
        let is_root = spec.kind == IoctlKind::Custom(HandlerKind::RmAllocRootClient);
        if !is_root && self.require_client(h.root).is_err() {
            return self.alloc_status(addr, mem, &primary, &h, c::NV_ERR_INVALID_CLIENT);
        }
        match spec.kind {
            IoctlKind::Custom(HandlerKind::RmAllocEventOsEvent) => self.rm_alloc_event_os_event(
                fd,
                request,
                addr,
                mem,
                fds,
                primary,
                &h,
                spec,
                event_params,
            ),
            _ if event_params.is_some() => self.deny_alloc(addr, mem, &primary, &h, class),
            IoctlKind::Custom(HandlerKind::RmAllocMigPartition) => {
                self.rm_alloc_mig_partition(fd, request, addr, mem, fds, primary, &h, spec)
            }
            IoctlKind::Custom(HandlerKind::RmAllocMigExecPartition) => {
                self.rm_alloc_mig_exec_partition(fd, request, addr, mem, fds, primary, &h, spec)
            }
            IoctlKind::Simple { .. }
            | IoctlKind::Custom(
                HandlerKind::RmAllocRootClient
                | HandlerKind::RmAllocDevice
                | HandlerKind::RmAllocSubdevice
                | HandlerKind::RmAllocMemoryParams
                | HandlerKind::RmAllocVaspace
                | HandlerKind::RmAllocChannelGroup
                | HandlerKind::RmAllocChannelGpfifo
                | HandlerKind::RmAllocContextShare,
            ) => self.rm_alloc_plain(fd, request, addr, mem, primary, &h, spec),
            IoctlKind::Custom(_) => self.deny_alloc(addr, mem, &primary, &h, class),
        }
    }

    /// A refused class answers `NV_ERR_INVALID_CLASS` with return 0, as the driver does
    /// for a class it does not know (gVisor `rmAlloc`, `serverAllocResourceUnderLock`).
    fn deny_alloc<M: GuestMemory>(
        &self,
        addr: u64,
        mem: &M,
        primary: &[u8],
        h: &AllocHeader,
        class: u32,
    ) -> Result<i32> {
        self.record_denied(super::DeniedCall::Alloc(class));
        self.alloc_status(addr, mem, primary, h, c::NV_ERR_INVALID_CLASS)
    }

    /// Answers an allocation with `status` and return 0, without calling the driver.
    fn alloc_status<M: GuestMemory>(
        &self,
        addr: u64,
        mem: &M,
        primary: &[u8],
        h: &AllocHeader,
        status: u32,
    ) -> Result<i32> {
        let mut out = primary.to_vec();
        out[h.status_off..h.status_off + 4].copy_from_slice(&status.to_le_bytes());
        mem.write_bytes(addr, &out)?;
        Ok(0)
    }

    /// Classes whose parameters hold no pointer or descriptor. gVisor `rmAllocSimple`,
    /// `rmAllocNoParams`, `rmAllocRootClient` and the dependency-tracking variants.
    #[allow(clippy::too_many_arguments)]
    fn rm_alloc_plain<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        primary: Vec<u8>,
        h: &AllocHeader,
        spec: &RmAllocSpec,
    ) -> Result<i32> {
        let class = spec.class_id;
        let deps = dependency_fields(spec).ok_or_else(|| {
            invalid(format!(
                "{}: ABI table layout {:?}/{} B matches no generated struct",
                spec.name(),
                spec.struct_name(),
                spec.max_payload
            ))
        })?;
        let size = spec.max_payload as usize;
        let mut params = if h.params != 0 && size != 0 {
            Some(read_guest(mem, h.params, size)?)
        } else {
            None
        };
        let rights = if h.rights != 0 {
            Some(read_guest(mem, h.rights, RsAccessMask::SIZE)?)
        } else {
            None
        };

        if spec.kind != IoctlKind::Custom(HandlerKind::RmAllocRootClient) {
            self.precheck_parent(h.root, h.parent)?;
        }
        let mut device_id = None;
        let tracked = match spec.kind {
            IoctlKind::Custom(HandlerKind::RmAllocRootClient) => Tracked::Client,
            IoctlKind::Custom(HandlerKind::RmAllocDevice) => {
                // Null parameters mean host device instance 0, whoever it is assigned to.
                let p = params
                    .as_mut()
                    .ok_or_else(|| invalid("NV01_DEVICE_0 needs pAllocParms".into()))?;
                let q = Nv0080AllocParameters::from_bytes(p).map_err(abi_err)?;
                let host = self.host_device_instance(q.device_id)?;
                for client in [q.h_client_share.0, q.h_target_client.0] {
                    if client != 0 {
                        self.require_client(client)?;
                    }
                }
                device_id = Some(q.device_id);
                let off = offset_of!(Nv0080AllocParameters, device_id);
                p[off..off + 4].copy_from_slice(&host.to_le_bytes());
                Tracked::Object(RmObjectKind::Device {
                    virtual_gpu_index: q.device_id,
                })
            }
            _ if class == c::GT200_DEBUGGER => {
                // The debugged client must be this guest's (see `FIFO_DISABLE_CHANNELS`).
                let p = params
                    .as_ref()
                    .ok_or_else(|| invalid("GT200_DEBUGGER needs pAllocParms".into()))?;
                let q = Nv83deAllocParameters::from_bytes(p).map_err(abi_err)?;
                if q.h_app_client.0 != 0 {
                    self.require_client(q.h_app_client.0)?;
                }
                Tracked::Object(RmObjectKind::MiscNonRestorable {
                    class_id: class.raw(),
                })
            }
            IoctlKind::Custom(HandlerKind::RmAllocSubdevice) => {
                let parent = self.with_object_tree(|t| {
                    t.get(RmClientHandle(h.root), RmObjectHandle(h.parent))
                        .map(|n| n.kind)
                });
                let Some(RmObjectKind::Device { virtual_gpu_index }) = parent else {
                    return Err(invalid(format!(
                        "NV20_SUBDEVICE_0 parent 0x{:x} is not a device",
                        h.parent
                    )));
                };
                Tracked::Object(RmObjectKind::SubDevice { virtual_gpu_index })
            }
            IoctlKind::Custom(HandlerKind::RmAllocMemoryParams) => {
                let vram =
                    class == c::NV01_MEMORY_LOCAL_USER || class == c::NV01_MEMORY_LOCAL_PRIVILEGED;
                if let Some(p) = &params {
                    let q = NvMemoryAllocationParams::from_bytes(p).map_err(abi_err)?;
                    if vram && q.size > MAX_GPU_ALLOC_BYTES {
                        return Err(invalid(format!(
                            "{}: size {} exceeds cap {MAX_GPU_ALLOC_BYTES}",
                            spec.name(),
                            q.size
                        )));
                    }
                }
                Tracked::Memory { vram }
            }
            _ if class == c::NV01_MEMORY_VIRTUAL => {
                Tracked::Object(RmObjectKind::DeviceMemory { bytes: 0 })
            }
            _ if is_compute_plumbing(class) => Tracked::Object(RmObjectKind::ComputeContext),
            _ if spec.required_caps == crate::abi::DriverCapabilities::GRAPHICS => {
                Tracked::Object(RmObjectKind::GraphicsContext)
            }
            _ if spec.required_caps == crate::abi::DriverCapabilities::VIDEO => {
                Tracked::Object(RmObjectKind::VideoContext)
            }
            _ => Tracked::Object(RmObjectKind::MiscNonRestorable {
                class_id: class.raw(),
            }),
        };

        let mut block = StagedBlock::new(primary.clone());
        // A class without parameters gets a null pointer whatever the guest passed.
        block.bytes[h.params_off..h.params_off + 8].fill(0);
        let params_at = params.as_ref().map(|p| block.push(h.params_off, p));
        let rights_at = rights.as_ref().map(|r| block.push(h.rights_off, r));
        let ret = self.passthrough.dispatch_block(fd, request, &mut block)?;
        if ret < 0 {
            return Ok(ret);
        }
        let ptr = h.params_off..h.params_off + 8;
        block.bytes[ptr.clone()].copy_from_slice(&primary[ptr]);

        let out_params = params_at.map(|at| block.bytes[at..at + size].to_vec());
        if read_u32(&block.bytes, h.status_off) == 0 {
            let new = read_u32(&block.bytes, h.new_off);
            let kind = match tracked {
                Tracked::Client => None,
                Tracked::Object(kind) => Some(kind),
                Tracked::Memory { vram } => {
                    let bytes = match &out_params {
                        Some(p) if vram => NvMemoryAllocationParams::from_bytes(p)
                            .map_err(abi_err)?
                            .size
                            .min(MAX_GPU_ALLOC_BYTES),
                        _ => 0,
                    };
                    Some(RmObjectKind::DeviceMemory { bytes })
                }
            };
            let dep_handles: Vec<u32> = match &out_params {
                Some(p) => deps.iter().map(|&off| read_u32(p, off)).collect(),
                None => Vec::new(),
            };
            let is_client = kind.is_none();
            if let Err(e) = self.track_alloc(h.root, h.parent, new, kind, &dep_handles) {
                self.free_untracked(fd, h.root, new);
                return Err(e);
            }
            if is_client {
                let mut fds = self.client_fds.lock().unwrap_or_else(|e| e.into_inner());
                fds.insert(new, fd.broker_fd);
            }
        }

        if let (Some(mut p), Some(guest_id)) = (out_params.clone(), device_id) {
            let off = offset_of!(Nv0080AllocParameters, device_id);
            p[off..off + 4].copy_from_slice(&guest_id.to_le_bytes());
            mem.write_bytes(h.params, &p)?;
        } else if let Some(p) = &out_params {
            mem.write_bytes(h.params, p)?;
        }
        if let Some(at) = rights_at {
            mem.write_bytes(h.rights, &block.bytes[at..at + RsAccessMask::SIZE])?;
        }
        mem.write_bytes(addr, &block.bytes[..primary.len()])?;
        Ok(ret)
    }

    /// `NV01_EVENT_OS_EVENT`. gVisor `frontend.go` `rmAllocEventOSEvent`.
    #[allow(clippy::too_many_arguments)]
    fn rm_alloc_event_os_event<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        fds: &dyn GuestFdTable,
        primary: Vec<u8>,
        h: &AllocHeader,
        spec: &RmAllocSpec,
        nested: Option<Vec<u8>>,
    ) -> Result<i32> {
        const SIZE: usize = Nv0005AllocParameters::SIZE;
        if spec.struct_name() != Some(Nv0005AllocParameters::C_NAME)
            || spec.max_payload as usize != SIZE
        {
            return Err(invalid(format!("{}: ABI table layout drift", spec.name())));
        }
        if h.rights != 0 || h.params == 0 {
            return Err(invalid(
                "NV01_EVENT_OS_EVENT needs pAllocParms and no pRightsRequested".into(),
            ));
        }
        let nested = match nested {
            Some(n) => n,
            None => read_guest(mem, h.params, SIZE)?,
        };
        let n = Nv0005AllocParameters::from_bytes(&nested).map_err(abi_err)?;
        // The driver hangs the event on `hParentClient`'s `hSrcResource` without an
        // ownership check (`eventConstruct`): that client must be this guest's.
        if n.h_parent_client.0 != 0 {
            self.require_client(n.h_parent_client.0)?;
        }
        // `data` carries the event fd as a pointer-sized integer.
        let raw =
            i32::try_from(n.data.0).map_err(|_| invalid(format!("event fd {:#x}", n.data.0)))?;
        let event = self.embedded_fd(fds, raw, FdClass::Frontend)?;
        self.precheck_parent(h.root, h.parent)?;
        let mut staged = StagedIoctl {
            fd_patch: Some(FdPatch {
                offset: staged_nested_offset(primary.len())
                    + offset_of!(Nv0005AllocParameters, data),
                fd: event,
            }),
            primary,
            nested: Some((h.params_off, nested)),
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        if read_u32(&staged.primary, h.status_off) == 0 {
            let new = read_u32(&staged.primary, h.new_off);
            let kind = RmObjectKind::EventOsDescriptor { broker_fd: event };
            if let Err(e) = self.track_alloc(h.root, h.parent, new, Some(kind), &[]) {
                self.free_untracked(fd, h.root, new);
                return Err(e);
            }
        }
        if let Some((_, nested)) = &staged.nested {
            mem.write_bytes(h.params, nested)?;
        }
        mem.write_bytes(addr, &staged.primary)?;
        Ok(ret)
    }

    /// `AMPERE_SMC_PARTITION_REF` (`NVC637_ALLOCATION_PARAMETERS`): MIG GPU Instance
    /// subscription. Enforces that the parent is a subdevice of an assigned MIG GPU,
    /// `swizzId` matches the assigned `gi_id`, and `capDescriptor` is the assigned GI
    /// `/dev/nvidia-caps/nvidia-cap<N>` descriptor.
    #[allow(clippy::too_many_arguments)]
    fn rm_alloc_mig_partition<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        fds: &dyn GuestFdTable,
        primary: Vec<u8>,
        h: &AllocHeader,
        spec: &RmAllocSpec,
    ) -> Result<i32> {
        type P = Nvc637AllocationParameters;
        if spec.struct_name() != Some(P::C_NAME) || spec.max_payload as usize != P::SIZE {
            return Err(invalid(format!("{}: ABI table layout drift", spec.name())));
        }
        if h.rights != 0 || h.params == 0 {
            return Err(invalid(
                "AMPERE_SMC_PARTITION_REF needs pAllocParms and no pRightsRequested".into(),
            ));
        }
        self.precheck_parent(h.root, h.parent)?;
        let gpu_index = self.with_object_tree(|t| {
            match t
                .get(RmClientHandle(h.root), RmObjectHandle(h.parent))?
                .kind
            {
                RmObjectKind::SubDevice { virtual_gpu_index } => Some(virtual_gpu_index),
                _ => None,
            }
        });
        let Some(gpu_index) = gpu_index else {
            return Err(invalid(format!(
                "AMPERE_SMC_PARTITION_REF parent 0x{:x} is not a subdevice",
                h.parent
            )));
        };
        let mig = self
            .assigned_gpus
            .get(gpu_index as usize)
            .and_then(|g| g.mig_slice.as_ref())
            .ok_or_else(|| {
                PassthroughError::DeviceNotAssigned(format!(
                    "GPU {gpu_index} has no assigned MIG slice"
                ))
            })?;
        let nested = read_guest(mem, h.params, P::SIZE)?;
        let n = P::from_bytes(&nested).map_err(abi_err)?;
        if n.swizz_id != mig.gi_id {
            return Err(PassthroughError::DeviceNotAssigned(format!(
                "MIG GI swizzId {} (assigned GI {})",
                n.swizz_id, mig.gi_id
            )));
        }
        let raw_cap = i32::try_from(n.cap_descriptor)
            .ok()
            .filter(|&v| v >= 0)
            .ok_or_else(|| {
                invalid(format!(
                    "AMPERE_SMC_PARTITION_REF: invalid capDescriptor {:#x}",
                    n.cap_descriptor
                ))
            })?;
        let cap_fd = self.embedded_fd(fds, raw_cap, FdClass::MigCap(mig.gi_cap_minor))?;
        let gi_id = mig.gi_id;
        let mut staged = StagedIoctl {
            fd_patch: Some(FdPatch {
                offset: staged_nested_offset(primary.len()) + offset_of!(P, cap_descriptor),
                fd: cap_fd,
            }),
            primary,
            nested: Some((h.params_off, nested)),
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        if read_u32(&staged.primary, h.status_off) == 0 {
            let new = read_u32(&staged.primary, h.new_off);
            let kind = RmObjectKind::MigPartitionRef {
                gi_id,
                ci_id: u32::MAX,
            };
            if let Err(e) = self.track_alloc(h.root, h.parent, new, Some(kind), &[]) {
                self.free_untracked(fd, h.root, new);
                return Err(e);
            }
        }
        if let Some((_, nested)) = &staged.nested {
            mem.write_bytes(h.params, nested)?;
        }
        mem.write_bytes(addr, &staged.primary)?;
        Ok(ret)
    }

    /// `AMPERE_SMC_EXEC_PARTITION_REF` (`NVC638_ALLOCATION_PARAMETERS`): MIG Compute
    /// Instance subscription. Enforces that the parent is a tracked GI subscription on an
    /// assigned MIG GPU, `execPartitionId` matches the assigned `ci_id`, and
    /// `capDescriptor` is the assigned CI `/dev/nvidia-caps/nvidia-cap<N>` descriptor.
    #[allow(clippy::too_many_arguments)]
    fn rm_alloc_mig_exec_partition<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        fds: &dyn GuestFdTable,
        primary: Vec<u8>,
        h: &AllocHeader,
        spec: &RmAllocSpec,
    ) -> Result<i32> {
        type P = Nvc638AllocationParameters;
        if spec.struct_name() != Some(P::C_NAME) || spec.max_payload as usize != P::SIZE {
            return Err(invalid(format!("{}: ABI table layout drift", spec.name())));
        }
        if h.rights != 0 || h.params == 0 {
            return Err(invalid(
                "AMPERE_SMC_EXEC_PARTITION_REF needs pAllocParms and no pRightsRequested".into(),
            ));
        }
        self.precheck_parent(h.root, h.parent)?;
        let parent_gi = self.with_object_tree(|t| {
            let gi_node = t.get(RmClientHandle(h.root), RmObjectHandle(h.parent))?;
            let RmObjectKind::MigPartitionRef { gi_id, ci_id } = gi_node.kind else {
                return None;
            };
            if ci_id != u32::MAX {
                return None;
            }
            let subdev_slot = gi_node.parent?;
            let RmObjectKind::SubDevice { virtual_gpu_index } = t.get_by_slot(subdev_slot)?.kind
            else {
                return None;
            };
            Some((virtual_gpu_index, gi_id))
        });
        let Some((gpu_index, parent_gi_id)) = parent_gi else {
            return Err(invalid(format!(
                "AMPERE_SMC_EXEC_PARTITION_REF parent 0x{:x} is not a MIG GI subscription",
                h.parent
            )));
        };
        let mig = self
            .assigned_gpus
            .get(gpu_index as usize)
            .and_then(|g| g.mig_slice.as_ref())
            .filter(|m| m.gi_id == parent_gi_id)
            .ok_or_else(|| {
                PassthroughError::DeviceNotAssigned(format!(
                    "GPU {gpu_index} MIG GI {parent_gi_id} not assigned"
                ))
            })?;
        let nested = read_guest(mem, h.params, P::SIZE)?;
        let n = P::from_bytes(&nested).map_err(abi_err)?;
        if n.exec_partition_id != mig.ci_id {
            return Err(PassthroughError::DeviceNotAssigned(format!(
                "MIG CI execPartitionId {} (assigned CI {})",
                n.exec_partition_id, mig.ci_id
            )));
        }
        let raw_cap = i32::try_from(n.cap_descriptor)
            .ok()
            .filter(|&v| v >= 0)
            .ok_or_else(|| {
                invalid(format!(
                    "AMPERE_SMC_EXEC_PARTITION_REF: invalid capDescriptor {:#x}",
                    n.cap_descriptor
                ))
            })?;
        let cap_fd = self.embedded_fd(fds, raw_cap, FdClass::MigCap(mig.ci_cap_minor))?;
        let (gi_id, ci_id) = (mig.gi_id, mig.ci_id);
        let mut staged = StagedIoctl {
            fd_patch: Some(FdPatch {
                offset: staged_nested_offset(primary.len()) + offset_of!(P, cap_descriptor),
                fd: cap_fd,
            }),
            primary,
            nested: Some((h.params_off, nested)),
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        if read_u32(&staged.primary, h.status_off) == 0 {
            let new = read_u32(&staged.primary, h.new_off);
            let kind = RmObjectKind::MigPartitionRef { gi_id, ci_id };
            if let Err(e) = self.track_alloc(h.root, h.parent, new, Some(kind), &[]) {
                self.free_untracked(fd, h.root, new);
                return Err(e);
            }
        }
        if let Some((_, nested)) = &staged.nested {
            mem.write_bytes(h.params, nested)?;
        }
        mem.write_bytes(addr, &staged.primary)?;
        Ok(ret)
    }

    /// Real-layout `NV_ESC_RM_FREE`. gVisor `frontend.go` `rmFree`.
    pub(super) fn rm_free<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
    ) -> Result<i32> {
        exact_frontend_len(request, len, Nvos00Parameters::SIZE)?;
        let primary = read_guest(mem, addr, len)?;
        let p = Nvos00Parameters::from_bytes(&primary).map_err(abi_err)?;
        self.require_client(p.h_root.0)?;
        let mut block = StagedBlock::new(primary);
        let ret = self.passthrough.dispatch_block(fd, request, &mut block)?;
        if ret < 0 {
            return Ok(ret);
        }
        let out = Nvos00Parameters::from_bytes(&block.bytes).map_err(abi_err)?;
        if out.status == 0 {
            let (client, object) = (RmClientHandle(p.h_root.0), RmObjectHandle(p.h_object_old.0));
            // Objects the driver made on its own are not in the tree; that is not an error.
            let report = self.with_object_tree_mut(|t| {
                if object.0 == client.0 {
                    t.free_client(client)
                } else {
                    t.free_object(client, object)
                }
            });
            if object.0 == client.0 {
                self.forget_client_fd(client.0);
            }
            if let Ok(report) = report {
                self.release_os_descriptors(&report);
            }
        }
        mem.write_bytes(addr, &block.bytes)?;
        Ok(ret)
    }

    /// Frees an object the driver created that the proxy could not record, so nothing
    /// untracked outlives the call (best effort; the driver frees it with its client
    /// otherwise).
    pub(super) fn free_untracked(&self, fd: &PassthroughFd, client: u32, object: u32) {
        let p = Nvos00Parameters {
            h_root: crate::abi::NvHandle(client),
            h_object_parent: crate::abi::NvHandle(0),
            h_object_old: crate::abi::NvHandle(object),
            status: 0,
        };
        let mut block = StagedBlock::new(p.to_bytes().to_vec());
        let request = super::staged::nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE as u32);
        let _ = self.passthrough.dispatch_block(fd, request, &mut block);
    }

    /// Host device instance of the assigned GPU the guest calls `virtual_index`, as the
    /// driver reported it through `NV0000_CTRL_CMD_GPU_GET_ID_INFO[_V2]`.
    fn host_device_instance(&self, virtual_index: u32) -> Result<u32> {
        let not_assigned =
            |why: &str| PassthroughError::DeviceNotAssigned(format!("device {virtual_index}{why}"));
        if self.assigned_gpus.get(virtual_index as usize).is_none() {
            return Err(not_assigned(""));
        }
        self.device_instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&virtual_index)
            .copied()
            .ok_or_else(|| not_assigned(": host instance unknown before GPU_GET_ID_INFO"))
    }

    fn precheck_parent(&self, client: u32, parent: u32) -> Result<()> {
        self.require_client(client)?;
        self.with_object_tree(|t| {
            t.get(RmClientHandle(client), RmObjectHandle(parent))
                .map(|_| ())
                .ok_or_else(|| invalid(format!("unknown RM parent (0x{client:x}, 0x{parent:x})")))
        })
    }

    /// Records an object the driver just created (`kind` `None`: a root client). A node
    /// already under that handle is stale, since the driver considered the handle free.
    pub(super) fn track_alloc(
        &self,
        client: u32,
        parent: u32,
        new: u32,
        kind: Option<RmObjectKind>,
        deps: &[u32],
    ) -> Result<()> {
        let err = |e: crate::object_tree::ObjectTreeError| invalid(e.to_string());
        let mut stale = None;
        let r = self.with_object_tree_mut(|t| {
            let Some(kind) = kind else {
                let c = RmClientHandle(new);
                stale = t.free_client(c).ok();
                return t.create_client(c).map(|_| ()).map_err(err);
            };
            let (c, o) = (RmClientHandle(client), RmObjectHandle(new));
            stale = t.free_object(c, o).ok();
            t.alloc_object(c, RmObjectHandle(parent), o, kind)
                .map_err(err)?;
            for &dep in deps {
                let dep = RmObjectHandle(dep);
                if dep != o && t.get(c, dep).is_some() {
                    t.add_dependency((c, o), (c, dep)).map_err(err)?;
                }
            }
            Ok(())
        });
        if let Some(report) = stale {
            self.release_os_descriptors(&report);
        }
        r
    }
}
