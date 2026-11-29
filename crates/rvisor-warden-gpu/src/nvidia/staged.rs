//! NVIDIA ioctls whose parameters embed host descriptors or nested pointers.
//!
//! Ported from gVisor `pkg/sentry/devices/nvproxy` (`frontend.go`, `uvm.go`) onto the
//! Clang-extracted layouts in [`crate::abi`]. Each handler copies the guest struct in
//! once, resolves embedded guest descriptors to broker descriptors of the right
//! class, and issues the ioctl as a [`StagedIoctl`]: the broker writes the descriptor
//! (and relocates the nested pointer) on its private copy, so no guest-chosen fd
//! number or address reaches the driver. Copy-out restores the guest's own fd,
//! pointer and UUID bytes. Only ABI-wired proxies take this path.

use core::mem::{offset_of, size_of};

use crate::abi::constants as c;
use crate::abi::structs::{
    Nv0000CtrlOsUnixExportObjectToFdParams, Nv0000CtrlOsUnixGetExportObjectInfoParams,
    Nv0000CtrlOsUnixImportObjectFromFdParams, Nv0005AllocParameters, NvIoctlAllocOsEvent,
    NvIoctlCardInfo, NvIoctlFreeOsEvent, NvIoctlNvos02ParametersWithFd,
    NvIoctlNvos33ParametersWithFd, NvIoctlRegisterFd, NvIoctlXfer, Nvos21Parameters,
    Nvos32Parameters, Nvos54Parameters, Nvos55Parameters, Nvos64Parameters,
    UvmGpuMappingAttributes, UvmMapExternalAllocationParams, UvmMmInitializeParams,
    UvmRegisterChannelParams, UvmRegisterGpuParams, UvmRegisterGpuVaspaceParams,
};
use crate::abi::{AbiError, ClassId, DriverAbi, HandlerKind, IoctlKind, NvUuid};
use crate::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use crate::passthrough::{
    BrokerFdId, BrokerTransport, FdPatch, GuestFdTable, GuestMemory, PassthroughError,
    PassthroughFd, StagedIoctl, VirtualDeviceKind, staged_nested_offset,
};

use super::{
    GpuUuid, NV_MAX_DEVICES, NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
    NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
    NV2080_CTRL_CMD_GPU_GET_PARTITIONS, NvidiaProxy, capability_mask_to_driver_caps,
    extract_frontend_nr, is_untranslated_topology_or_isolation_rm_control, map_abi_error,
};

type Result<T> = std::result::Result<T, PassthroughError>;

/// Descriptor class a struct-embedded guest fd must name.
#[derive(Copy, Clone, Debug)]
enum FdClass {
    /// `/dev/nvidiactl` only.
    Ctl,
    /// `/dev/nvidiactl` or `/dev/nvidia<N>`.
    Frontend,
    /// `/dev/nvidia-uvm`.
    Uvm,
}

/// `nv_ioctl_card_info_t[NV_MAX_DEVICES]`, the block `NV_ESC_CARD_INFO` carries.
const CARD_INFO_LEN: usize = NV_MAX_DEVICES * NvIoctlCardInfo::SIZE;

fn invalid(msg: String) -> PassthroughError {
    PassthroughError::ValidationFailed(msg)
}

fn abi_err(e: AbiError) -> PassthroughError {
    PassthroughError::ValidationFailed(e.to_string())
}

/// `_IOWR('F', nr, size)`, the request gVisor's `frontendIoctlCmd` issues.
fn nv_iowr(nr: u32, size: u32) -> u64 {
    (3u64 << 30) | (u64::from(size) << 16) | (u64::from(c::NV_IOCTL_MAGIC) << 8) | u64::from(nr)
}

/// Requires `param_len` (and `_IOC_SIZE` when encoded) to be exactly `size`.
fn exact_frontend_len(request: u64, param_len: usize, size: usize) -> Result<()> {
    let ioc_ok = request <= 0xFF || ((request >> 16) & 0x3FFF) as usize == size;
    if param_len != size || !ioc_ok {
        return Err(invalid(format!(
            "ioctl 0x{request:x}: parameter size {param_len} (or _IOC_SIZE) must be {size}"
        )));
    }
    Ok(())
}

/// Fails closed unless the active ABI table describes this command with exactly `c_name`
/// of `size` bytes (guards against per-version layout drift).
fn check_layout(
    name: &str,
    struct_name: Option<&str>,
    max: u32,
    c_name: &str,
    size: usize,
) -> Result<()> {
    if struct_name != Some(c_name) || max as usize != size {
        return Err(invalid(format!(
            "{name}: ABI table layout {struct_name:?}/{max} B does not match {c_name}/{size} B"
        )));
    }
    Ok(())
}

/// Little-endian `u64` at `off`; the low 4 bytes for a 32-bit field.
fn read_u64(buf: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    let n = buf.len().saturating_sub(off).min(8);
    b[..n].copy_from_slice(&buf[off..off + n]);
    u64::from_le_bytes(b)
}

fn read_guest<M: GuestMemory>(mem: &M, addr: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    mem.read_bytes(addr, &mut buf)?;
    Ok(buf)
}

/// RM controls whose payloads the flat (legacy layout) translator rewrites; the
/// real-layout path refuses them until real-layout enumeration filters exist.
const fn is_enumeration_rm_control(cmd: u32) -> bool {
    matches!(
        cmd,
        NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS
            | NV0000_CTRL_CMD_GPU_GET_PROBED_IDS
            | NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2
            | c::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID
            | NV2080_CTRL_CMD_GPU_GET_PARTITIONS
            | c::NV2080_CTRL_CMD_GPU_GET_PARTITIONS
    )
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    /// Handles ioctls that need staging; `None` leaves `request` to the flat translator.
    pub(super) fn staged_ioctl<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Option<Result<i32>> {
        let abi = self.driver_abi?;
        match fd.device_kind {
            VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. } => {
                let nr = extract_frontend_nr(request)?;
                let spec = abi.frontend_ioctl(nr)?;
                let IoctlKind::Custom(kind) = spec.kind else {
                    return None;
                };
                // Any other card table length is refused, never decoded in the flat layout.
                let card_info = nr == c::NV_ESC_CARD_INFO;
                if !card_info
                    && !matches!(
                        kind,
                        HandlerKind::FrontendRegisterFd
                            | HandlerKind::FrontendHasFd
                            | HandlerKind::RmAllocMemory
                            | HandlerKind::RmMapMemory
                            | HandlerKind::RmDupObject
                            | HandlerKind::RmVidHeapControl
                            | HandlerKind::RmControl
                            | HandlerKind::RmAlloc
                    )
                {
                    return None;
                }
                // Real-layout NVOS54 / NVOS21 / NVOS64 only; legacy flat blocks keep their path.
                let real_size = match kind {
                    HandlerKind::RmControl => len == Nvos54Parameters::SIZE,
                    HandlerKind::RmAlloc => {
                        len == Nvos21Parameters::SIZE || len == Nvos64Parameters::SIZE
                    }
                    _ => true,
                };
                if !real_size {
                    return None;
                }
                let caps = capability_mask_to_driver_caps(fd.capabilities);
                Some(
                    abi.check_frontend_ioctl(nr, caps, len as u32)
                        .map_err(|e| map_abi_error(request, e))
                        .and_then(|spec| {
                            let layout = |c_name, size| {
                                check_layout(
                                    spec.name,
                                    spec.struct_name,
                                    spec.max_payload,
                                    c_name,
                                    size,
                                )
                            };
                            match kind {
                                _ if card_info => {
                                    layout(NvIoctlCardInfo::C_NAME, CARD_INFO_LEN)?;
                                    self.card_info(fd, request, addr, len, mem)
                                }
                                HandlerKind::FrontendRegisterFd => {
                                    layout(NvIoctlRegisterFd::C_NAME, NvIoctlRegisterFd::SIZE)?;
                                    self.register_fd(fd, request, addr, len, mem, fds)
                                }
                                HandlerKind::FrontendHasFd => {
                                    let c_name = if nr == c::NV_ESC_ALLOC_OS_EVENT {
                                        NvIoctlAllocOsEvent::C_NAME
                                    } else {
                                        NvIoctlFreeOsEvent::C_NAME
                                    };
                                    layout(c_name, NvIoctlAllocOsEvent::SIZE)?;
                                    self.os_event(fd, request, addr, len, mem, fds)
                                }
                                HandlerKind::RmAllocMemory => {
                                    layout(
                                        NvIoctlNvos02ParametersWithFd::C_NAME,
                                        NvIoctlNvos02ParametersWithFd::SIZE,
                                    )?;
                                    self.rm_alloc_memory(fd, request, addr, len, mem, fds)
                                }
                                HandlerKind::RmMapMemory => {
                                    layout(
                                        NvIoctlNvos33ParametersWithFd::C_NAME,
                                        NvIoctlNvos33ParametersWithFd::SIZE,
                                    )?;
                                    self.rm_map_memory(fd, request, addr, len, mem, fds)
                                }
                                HandlerKind::RmDupObject => {
                                    layout(Nvos55Parameters::C_NAME, Nvos55Parameters::SIZE)?;
                                    self.rm_dup_object(fd, request, addr, len, mem)
                                }
                                HandlerKind::RmVidHeapControl => {
                                    layout(Nvos32Parameters::C_NAME, Nvos32Parameters::SIZE)?;
                                    self.rm_vid_heap_control(fd, request, addr, len, mem)
                                }
                                HandlerKind::RmControl => {
                                    layout(Nvos54Parameters::C_NAME, Nvos54Parameters::SIZE)?;
                                    self.rm_control(abi, fd, request, addr, len, mem, fds)
                                }
                                _ => self.rm_alloc(abi, fd, request, addr, len, mem, fds),
                            }
                        }),
                )
            }
            VirtualDeviceKind::NvidiaUvm => {
                let cmd = u32::try_from(request).ok()?;
                let spec = abi.uvm_ioctl(cmd)?;
                let IoctlKind::Custom(
                    kind @ (HandlerKind::UvmHasFrontendFd | HandlerKind::UvmMmInitialize),
                ) = spec.kind
                else {
                    return None;
                };
                // Guest VAs interpreted in the broker's va_space: denied until the native
                // probe shows broker/stub address-space semantics.
                if matches!(
                    cmd,
                    c::UVM_REGISTER_CHANNEL | c::UVM_MAP_EXTERNAL_ALLOCATION
                ) {
                    return Some(Err(PassthroughError::IoctlDenied {
                        request,
                        required: crate::passthrough::CapabilityMask::NONE,
                    }));
                }
                let caps = capability_mask_to_driver_caps(fd.capabilities);
                Some(
                    abi.check_uvm_ioctl(cmd, caps, len as u32)
                        .map_err(|e| map_abi_error(request, e))
                        .and_then(|spec| {
                            let (c_name, size) = match (kind, cmd) {
                                (HandlerKind::UvmMmInitialize, _) => {
                                    (UvmMmInitializeParams::C_NAME, UvmMmInitializeParams::SIZE)
                                }
                                (_, c::UVM_REGISTER_GPU) => {
                                    (UvmRegisterGpuParams::C_NAME, UvmRegisterGpuParams::SIZE)
                                }
                                (_, c::UVM_REGISTER_GPU_VASPACE) => (
                                    UvmRegisterGpuVaspaceParams::C_NAME,
                                    UvmRegisterGpuVaspaceParams::SIZE,
                                ),
                                (_, c::UVM_REGISTER_CHANNEL) => (
                                    UvmRegisterChannelParams::C_NAME,
                                    UvmRegisterChannelParams::SIZE,
                                ),
                                (_, c::UVM_MAP_EXTERNAL_ALLOCATION) => (
                                    UvmMapExternalAllocationParams::C_NAME,
                                    UvmMapExternalAllocationParams::SIZE,
                                ),
                                _ => {
                                    return Err(PassthroughError::IoctlDenied {
                                        request,
                                        required: crate::passthrough::CapabilityMask::NONE,
                                    });
                                }
                            };
                            check_layout(
                                spec.name,
                                spec.struct_name,
                                spec.max_payload,
                                c_name,
                                size,
                            )?;
                            if len != size {
                                return Err(invalid(format!(
                                    "{}: parameter size {len} must be {size}",
                                    spec.name
                                )));
                            }
                            if kind == HandlerKind::UvmMmInitialize {
                                self.uvm_mm_initialize(fd, request, addr, mem, fds)
                            } else {
                                self.uvm_has_frontend_fd(fd, cmd, request, addr, len, mem, fds)
                            }
                        }),
                )
            }
            VirtualDeviceKind::NvidiaCaps { .. } | VirtualDeviceKind::Custom { .. } => None,
        }
    }

    /// `NV_ESC_IOCTL_XFER_CMD`: the enclosed ioctl, issued directly. gVisor `frontend.go`
    /// `frontendIoctlXfer`. Returns `(inner request, inner params addr, inner size)`.
    pub(super) fn unwrap_xfer<M: GuestMemory>(
        &self,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
    ) -> Result<(u64, u64, usize)> {
        let abi = self.driver_abi.ok_or(PassthroughError::IoctlDenied {
            request,
            required: crate::passthrough::CapabilityMask::NONE,
        })?;
        let spec = abi
            .frontend_ioctl(c::NV_ESC_IOCTL_XFER_CMD)
            .ok_or_else(|| invalid("NV_ESC_IOCTL_XFER_CMD missing from ABI table".into()))?;
        check_layout(
            spec.name,
            spec.struct_name,
            spec.max_payload,
            NvIoctlXfer::C_NAME,
            NvIoctlXfer::SIZE,
        )?;
        exact_frontend_len(request, len, NvIoctlXfer::SIZE)?;
        let x = NvIoctlXfer::from_bytes(&read_guest(mem, addr, len)?).map_err(abi_err)?;
        // The inner ioctl must fit `_IOC_NRBITS` / `_IOC_SIZEBITS` and cannot nest.
        if x.cmd == c::NV_ESC_IOCTL_XFER_CMD || x.cmd >= 1 << 8 || x.size >= 1 << 14 {
            return Err(invalid(format!(
                "NV_ESC_IOCTL_XFER_CMD: invalid inner cmd 0x{:x} size {}",
                x.cmd, x.size
            )));
        }
        Ok((nv_iowr(x.cmd, x.size), x.ptr.0, x.size as usize))
    }

    fn embedded_fd(&self, fds: &dyn GuestFdTable, raw: i32, class: FdClass) -> Result<BrokerFdId> {
        self.embedded_entry(fds, raw, class).map(|e| e.broker_fd)
    }

    fn embedded_entry(
        &self,
        fds: &dyn GuestFdTable,
        raw: i32,
        class: FdClass,
    ) -> Result<PassthroughFd> {
        let guest_fd = fds
            .resolve(raw)
            .ok_or_else(|| invalid(format!("embedded fd {raw} is not open")))?;
        let entry = self
            .passthrough
            .lookup_fd(guest_fd)
            .ok_or(PassthroughError::UnknownGuestFd(guest_fd))?;
        let ok = match class {
            FdClass::Ctl => matches!(entry.device_kind, VirtualDeviceKind::NvidiaCtl),
            FdClass::Frontend => matches!(
                entry.device_kind,
                VirtualDeviceKind::NvidiaCtl | VirtualDeviceKind::NvidiaGpu { .. }
            ),
            FdClass::Uvm => matches!(entry.device_kind, VirtualDeviceKind::NvidiaUvm),
        };
        if !ok {
            return Err(invalid(format!(
                "embedded fd {raw} is not a {class:?} descriptor"
            )));
        }
        Ok(entry)
    }

    fn host_uuid(&self, guest: &NvUuid) -> Result<NvUuid> {
        let requested = GpuUuid(guest.uuid);
        let gpu = self
            .assigned_gpus
            .iter()
            .find(|g| g.visible_uuid() == requested)
            .ok_or_else(|| PassthroughError::DeviceNotAssigned(format!("GPU UUID {requested}")))?;
        Ok(NvUuid {
            uuid: gpu.host_uuid.0,
        })
    }

    fn require_client(&self, client: u32) -> Result<()> {
        let c = RmClientHandle(client);
        self.with_object_tree(|t| t.get(c, RmObjectHandle(client)).map(|_| ()))
            .ok_or_else(|| invalid(format!("unknown RM client 0x{client:x}")))
    }

    fn precheck_new_object(&self, client: u32, parent: u32, object: u32) -> Result<()> {
        self.require_client(client)?;
        let c = RmClientHandle(client);
        self.with_object_tree(|t| {
            if t.get(c, RmObjectHandle(parent)).is_none() {
                return Err(invalid(format!(
                    "unknown RM parent (0x{client:x}, 0x{parent:x})"
                )));
            }
            if t.get(c, RmObjectHandle(object)).is_some() {
                return Err(invalid(format!(
                    "duplicate RM object (0x{client:x}, 0x{object:x})"
                )));
            }
            Ok(())
        })
    }

    fn track_object(
        &self,
        client: u32,
        parent: u32,
        object: u32,
        kind: RmObjectKind,
    ) -> Result<()> {
        self.with_object_tree_mut(|t| {
            t.alloc_object(
                RmClientHandle(client),
                RmObjectHandle(parent),
                RmObjectHandle(object),
                kind,
            )
            .map(|_| ())
            .map_err(|e| invalid(e.to_string()))
        })
    }

    /// Real-layout `NV_ESC_CARD_INFO`. gVisor passes the table through
    /// (`frontendIoctlBytes`); here the guest gets only its assigned GPUs, in slot, minor
    /// and GPU id renumbered `0..N`, with the driver's PCI and BAR fields for each and the
    /// host interrupt line zeroed.
    fn card_info<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
    ) -> Result<i32> {
        exact_frontend_len(request, len, CARD_INFO_LEN)?;
        let mut staged = StagedIoctl {
            primary: read_guest(mem, addr, len)?,
            nested: None,
            fd_patch: None,
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        let host: Vec<NvIoctlCardInfo> = staged
            .primary
            .as_chunks::<{ NvIoctlCardInfo::SIZE }>()
            .0
            .iter()
            .filter_map(|entry| NvIoctlCardInfo::from_bytes(entry).ok())
            .filter(|card| card.valid != 0)
            .collect();
        let mut out = vec![0u8; len];
        for gpu in &self.assigned_gpus {
            let Some(card) = host.iter().find(|h| h.minor_number == gpu.host_minor) else {
                continue;
            };
            let card = NvIoctlCardInfo {
                gpu_id: gpu.virtual_gpu_id,
                minor_number: gpu.virtual_index,
                interrupt_line: 0,
                dev_name: [0; 10],
                ..*card
            };
            let off = gpu.virtual_index as usize * NvIoctlCardInfo::SIZE;
            card.write_bytes(&mut out[off..]).map_err(abi_err)?;
        }
        mem.write_bytes(addr, &out)?;
        Ok(ret)
    }

    /// `NV_ESC_REGISTER_FD`. gVisor `frontend.go` `frontendRegisterFD`.
    fn register_fd<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        exact_frontend_len(request, len, NvIoctlRegisterFd::SIZE)?;
        let primary = read_guest(mem, addr, len)?;
        let p = NvIoctlRegisterFd::from_bytes(&primary).map_err(abi_err)?;
        let ctl = self.embedded_fd(fds, p.ctl_fd, FdClass::Ctl)?;
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch: Some(FdPatch {
                offset: offset_of!(NvIoctlRegisterFd, ctl_fd),
                fd: ctl,
            }),
        };
        // The driver never changes `ctl_fd`, so there is nothing to copy out.
        self.passthrough.dispatch_staged(fd, request, &mut staged)
    }

    /// `NV_ESC_ALLOC_OS_EVENT` / `NV_ESC_FREE_OS_EVENT`. gVisor `frontend.go`
    /// `frontendIoctlHasFD` (both structs share one layout).
    fn os_event<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        exact_frontend_len(request, len, NvIoctlAllocOsEvent::SIZE)?;
        let primary = read_guest(mem, addr, len)?;
        let p = NvIoctlAllocOsEvent::from_bytes(&primary).map_err(abi_err)?;
        let event = self.embedded_fd(fds, p.fd as i32, FdClass::Frontend)?;
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch: Some(FdPatch {
                offset: offset_of!(NvIoctlAllocOsEvent, fd),
                fd: event,
            }),
        };
        self.finish(fd, request, addr, mem, &mut staged, 0)
    }

    /// `NV_ESC_RM_ALLOC_MEMORY`. gVisor `frontend.go` `rmAllocMemory`,
    /// `rmAllocMemorySystem`, `rmAllocMemorySimple`. `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`
    /// (`rmAllocOSDescriptor`) needs guest page pinning and stays refused.
    fn rm_alloc_memory<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        exact_frontend_len(request, len, NvIoctlNvos02ParametersWithFd::SIZE)?;
        let mut primary = read_guest(mem, addr, len)?;
        let p = NvIoctlNvos02ParametersWithFd::from_bytes(&primary).map_err(abi_err)?;
        let q = p.params;
        let class = ClassId::new(q.h_class);
        let fd_offset = offset_of!(NvIoctlNvos02ParametersWithFd, fd);
        let mut mmap_ctx = None;
        let (fd_patch, kind) = if class == c::NV01_MEMORY_SYSTEM {
            let map = self.embedded_entry(fds, p.fd, FdClass::Frontend)?;
            // gVisor `rmAllocMemorySystem`: memory mapped right away gets an mmap context.
            let alloc_none = (q.flags >> 16) & 0x3 == 1;
            let no_map = (q.flags >> 30) & 0x3 == 1;
            if !alloc_none && !no_map {
                if self.mmap_length(map.guest_fd).is_some() {
                    return Err(invalid("mapping fd already has an mmap context".into()));
                }
                mmap_ctx = Some(map.guest_fd);
            }
            // System memory: checkpointable, no VRAM.
            (
                Some(FdPatch {
                    offset: fd_offset,
                    fd: map.broker_fd,
                }),
                RmObjectKind::DeviceMemory { bytes: 0 },
            )
        } else if class == c::NV01_MEMORY_LOCAL_PRIVILEGED || class == c::NV01_MEMORY_LOCAL_USER {
            // These classes ignore `fd`; clobber it so no guest number reaches the driver.
            primary[fd_offset..fd_offset + 4].copy_from_slice(&(-1i32).to_le_bytes());
            (
                None,
                RmObjectKind::DeviceMemory {
                    bytes: q.limit.saturating_add(1),
                },
            )
        } else {
            return Err(PassthroughError::IoctlDenied {
                request: u64::from(q.h_class),
                required: crate::passthrough::CapabilityMask::NONE,
            });
        };
        self.precheck_new_object(q.h_root.0, q.h_object_parent.0, q.h_object_new.0)?;
        let orig_fd = p.fd;
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch,
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        let out = NvIoctlNvos02ParametersWithFd::from_bytes(&staged.primary).map_err(abi_err)?;
        if out.params.status == 0 {
            self.track_object(q.h_root.0, q.h_object_parent.0, q.h_object_new.0, kind)?;
            if let Some(map) = mmap_ctx {
                let len = out.params.limit.saturating_add(1);
                self.mmap_contexts().entry(map).or_insert(len);
            }
        }
        staged.primary[fd_offset..fd_offset + 4].copy_from_slice(&orig_fd.to_le_bytes());
        mem.write_bytes(addr, &staged.primary)?;
        Ok(ret)
    }

    /// `NV_ESC_RM_MAP_MEMORY`. gVisor `frontend.go` `rmMapMemory`: on `NV_OK` the mapping
    /// fd gets an mmap context of `length` bytes, which its later `mmap` must match.
    fn rm_map_memory<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        exact_frontend_len(request, len, NvIoctlNvos33ParametersWithFd::SIZE)?;
        let primary = read_guest(mem, addr, len)?;
        let p = NvIoctlNvos33ParametersWithFd::from_bytes(&primary).map_err(abi_err)?;
        let map = self.embedded_entry(fds, p.fd, FdClass::Frontend)?;
        if self.mmap_length(map.guest_fd).is_some() {
            return Err(invalid("mapping fd already has an mmap context".into()));
        }
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch: Some(FdPatch {
                offset: offset_of!(NvIoctlNvos33ParametersWithFd, fd),
                fd: map.broker_fd,
            }),
        };
        let ret = self.finish(fd, request, addr, mem, &mut staged, 0)?;
        let out = NvIoctlNvos33ParametersWithFd::from_bytes(&staged.primary).map_err(abi_err)?;
        if ret >= 0 && out.params.status == 0 {
            self.mmap_contexts()
                .entry(map.guest_fd)
                .or_insert(out.params.length);
        }
        Ok(ret)
    }

    /// `NV_ESC_RM_DUP_OBJECT`. gVisor `frontend.go` `rmDupObject`, `object.go` `objDup`.
    fn rm_dup_object<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
    ) -> Result<i32> {
        exact_frontend_len(request, len, Nvos55Parameters::SIZE)?;
        let primary = read_guest(mem, addr, len)?;
        let p = Nvos55Parameters::from_bytes(&primary).map_err(abi_err)?;
        self.require_client(p.h_client_src.0)?;
        let src = self
            .with_object_tree(|t| {
                t.get(
                    RmClientHandle(p.h_client_src.0),
                    RmObjectHandle(p.h_object_src.0),
                )
                .map(|n| n.kind)
            })
            .ok_or_else(|| invalid(format!("unknown RM dup source 0x{:x}", p.h_object_src.0)))?;
        if matches!(src, RmObjectKind::RootClient) {
            return Err(invalid("RM dup of a root client".into()));
        }
        self.precheck_new_object(p.h_client.0, p.h_parent.0, p.h_object.0)?;
        // The dup references the source's memory: count its bytes once.
        let kind = match src {
            RmObjectKind::DeviceMemory { .. } => RmObjectKind::DeviceMemory { bytes: 0 },
            RmObjectKind::UvmAllocation { .. } => RmObjectKind::UvmAllocation { bytes: 0 },
            other => other,
        };
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch: None,
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        let out = Nvos55Parameters::from_bytes(&staged.primary).map_err(abi_err)?;
        if out.status == 0 {
            self.track_object(p.h_client.0, p.h_parent.0, p.h_object.0, kind)?;
        }
        mem.write_bytes(addr, &staged.primary)?;
        Ok(ret)
    }

    /// Real-layout `NV_ESC_RM_CONTROL` (`NVOS54_PARAMETERS` + nested params). gVisor
    /// `frontend.go` `rmControl`, `rmControlSimple`, `ctrlHasFrontendFD`.
    #[allow(clippy::too_many_arguments)]
    fn rm_control<M: GuestMemory>(
        &self,
        abi: DriverAbi,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        exact_frontend_len(request, len, Nvos54Parameters::SIZE)?;
        let primary = read_guest(mem, addr, len)?;
        let p = Nvos54Parameters::from_bytes(&primary).map_err(abi_err)?;
        let caps = capability_mask_to_driver_caps(fd.capabilities);
        let spec = abi
            .check_rm_control(p.cmd, caps, p.params_size)
            .map_err(|e| map_abi_error(u64::from(p.cmd), e))?;
        let deny = PassthroughError::IoctlDenied {
            request: u64::from(p.cmd),
            required: crate::passthrough::CapabilityMask::NONE,
        };
        let size = p.params_size as usize;
        let fd_field = match spec.kind {
            IoctlKind::Simple { .. }
                if !is_untranslated_topology_or_isolation_rm_control(p.cmd)
                    && !is_enumeration_rm_control(p.cmd) =>
            {
                None
            }
            IoctlKind::Custom(HandlerKind::RmControlHasFrontendFd) => {
                let (c_name, sz, off) = match p.cmd {
                    c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD => (
                        Nv0000CtrlOsUnixExportObjectToFdParams::C_NAME,
                        Nv0000CtrlOsUnixExportObjectToFdParams::SIZE,
                        offset_of!(Nv0000CtrlOsUnixExportObjectToFdParams, fd),
                    ),
                    c::NV0000_CTRL_CMD_OS_UNIX_IMPORT_OBJECT_FROM_FD => (
                        Nv0000CtrlOsUnixImportObjectFromFdParams::C_NAME,
                        Nv0000CtrlOsUnixImportObjectFromFdParams::SIZE,
                        offset_of!(Nv0000CtrlOsUnixImportObjectFromFdParams, fd),
                    ),
                    c::NV0000_CTRL_CMD_OS_UNIX_GET_EXPORT_OBJECT_INFO => (
                        Nv0000CtrlOsUnixGetExportObjectInfoParams::C_NAME,
                        Nv0000CtrlOsUnixGetExportObjectInfoParams::SIZE,
                        offset_of!(Nv0000CtrlOsUnixGetExportObjectInfoParams, fd),
                    ),
                    _ => return Err(deny),
                };
                check_layout(spec.name, spec.struct_name, spec.max_payload, c_name, sz)?;
                if size != sz {
                    return Err(invalid(format!(
                        "{}: paramsSize {size} must be {sz}",
                        spec.name
                    )));
                }
                Some(off)
            }
            _ => return Err(deny),
        };

        let params_off = offset_of!(Nvos54Parameters, params);
        if size == 0 {
            if p.params.0 != 0 || fd_field.is_some() {
                return Err(invalid(
                    "NV_ESC_RM_CONTROL: paramsSize 0 with params".into(),
                ));
            }
            let mut staged = StagedIoctl {
                primary,
                nested: None,
                fd_patch: None,
            };
            return self.finish(fd, request, addr, mem, &mut staged, 0);
        }
        if p.params.0 == 0 {
            return Err(invalid("NV_ESC_RM_CONTROL: null params".into()));
        }
        let nested = read_guest(mem, p.params.0, size)?;
        let fd_patch = match fd_field {
            Some(off) => {
                let raw = i32::from_le_bytes(nested[off..off + 4].try_into().unwrap());
                Some(FdPatch {
                    offset: staged_nested_offset(primary.len()) + off,
                    fd: self.embedded_fd(fds, raw, FdClass::Frontend)?,
                })
            }
            None => None,
        };
        let mut staged = StagedIoctl {
            primary,
            nested: Some((params_off, nested)),
            fd_patch,
        };
        self.finish(fd, request, addr, mem, &mut staged, p.params.0)
    }

    /// Real-layout `NV_ESC_RM_ALLOC` (`NVOS21` / `NVOS64`) for `NV01_EVENT_OS_EVENT`.
    /// gVisor `frontend.go` `rmAlloc`, `rmAllocEventOSEvent`. Other real-layout classes
    /// fail closed here until their handlers are ported.
    #[allow(clippy::too_many_arguments)]
    fn rm_alloc<M: GuestMemory>(
        &self,
        abi: DriverAbi,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        let os64 = len == Nvos64Parameters::SIZE;
        exact_frontend_len(request, len, len)?;
        let primary = read_guest(mem, addr, len)?;
        let (root, parent, new, class, alloc_parms, rights) = if os64 {
            let p = Nvos64Parameters::from_bytes(&primary).map_err(abi_err)?;
            let h = (p.h_root.0, p.h_object_parent.0, p.h_object_new.0);
            (
                h.0,
                h.1,
                h.2,
                p.h_class,
                p.p_alloc_parms.0,
                p.p_rights_requested.0,
            )
        } else {
            let p = Nvos21Parameters::from_bytes(&primary).map_err(abi_err)?;
            (
                p.h_root.0,
                p.h_object_parent.0,
                p.h_object_new.0,
                p.h_class,
                p.p_alloc_parms.0,
                0,
            )
        };
        let caps = capability_mask_to_driver_caps(fd.capabilities);
        let spec = abi
            .check_rm_alloc(ClassId::new(class), caps, 0)
            .map_err(|e| map_abi_error(u64::from(class), e))?;
        if ClassId::new(class) != c::NV01_EVENT_OS_EVENT
            || spec.kind != IoctlKind::Custom(HandlerKind::RmAllocEventOsEvent)
        {
            return Err(PassthroughError::IoctlDenied {
                request: u64::from(class),
                required: crate::passthrough::CapabilityMask::NONE,
            });
        }
        check_layout(
            spec.name,
            spec.struct_name,
            spec.max_payload,
            Nv0005AllocParameters::C_NAME,
            Nv0005AllocParameters::SIZE,
        )?;
        if rights != 0 || alloc_parms == 0 {
            return Err(invalid(
                "NV01_EVENT_OS_EVENT needs pAllocParms and no pRightsRequested".into(),
            ));
        }
        let nested = read_guest(mem, alloc_parms, Nv0005AllocParameters::SIZE)?;
        let n = Nv0005AllocParameters::from_bytes(&nested).map_err(abi_err)?;
        // `data` carries the event fd as a pointer-sized integer.
        let raw =
            i32::try_from(n.data.0).map_err(|_| invalid(format!("event fd {:#x}", n.data.0)))?;
        let event = self.embedded_fd(fds, raw, FdClass::Frontend)?;
        self.precheck_new_object(root, parent, new)?;
        let ptr_off = if os64 {
            offset_of!(Nvos64Parameters, p_alloc_parms)
        } else {
            offset_of!(Nvos21Parameters, p_alloc_parms)
        };
        let mut staged = StagedIoctl {
            fd_patch: Some(FdPatch {
                offset: staged_nested_offset(primary.len())
                    + offset_of!(Nv0005AllocParameters, data),
                fd: event,
            }),
            primary,
            nested: Some((ptr_off, nested)),
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        let status = if os64 {
            Nvos64Parameters::from_bytes(&staged.primary)
                .map_err(abi_err)?
                .status
        } else {
            Nvos21Parameters::from_bytes(&staged.primary)
                .map_err(abi_err)?
                .status
        };
        if status == 0 {
            self.track_object(
                root,
                parent,
                new,
                RmObjectKind::EventOsDescriptor { broker_fd: event },
            )?;
        }
        self.write_out(addr, mem, &staged, alloc_parms)?;
        Ok(ret)
    }

    /// `UVM_REGISTER_GPU`, `UVM_REGISTER_GPU_VASPACE`, `UVM_REGISTER_CHANNEL`,
    /// `UVM_MAP_EXTERNAL_ALLOCATION`. gVisor `uvm.go` `uvmIoctlHasFrontendFD`, plus
    /// guest-visible -> host GPU UUID translation (restored on copy-out).
    #[allow(clippy::too_many_arguments)]
    fn uvm_has_frontend_fd<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        cmd: u32,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        let mut primary = read_guest(mem, addr, len)?;
        let guest = primary.clone();
        let (uuids, fd_offset) = match cmd {
            c::UVM_REGISTER_GPU => (
                vec![offset_of!(UvmRegisterGpuParams, gpu_uuid)],
                offset_of!(UvmRegisterGpuParams, rm_ctrl_fd),
            ),
            c::UVM_REGISTER_GPU_VASPACE => (
                vec![offset_of!(UvmRegisterGpuVaspaceParams, gpu_uuid)],
                offset_of!(UvmRegisterGpuVaspaceParams, rm_ctrl_fd),
            ),
            c::UVM_REGISTER_CHANNEL => (
                vec![offset_of!(UvmRegisterChannelParams, gpu_uuid)],
                offset_of!(UvmRegisterChannelParams, rm_ctrl_fd),
            ),
            _ => {
                let p = UvmMapExternalAllocationParams::from_bytes(&primary).map_err(abi_err)?;
                let max = p.per_gpu_attributes.len() as u64;
                if p.gpu_attributes_count > max {
                    return Err(invalid(format!(
                        "UVM_MAP_EXTERNAL_ALLOCATION: gpuAttributesCount {} > {max}",
                        p.gpu_attributes_count
                    )));
                }
                let base = offset_of!(UvmMapExternalAllocationParams, per_gpu_attributes)
                    + offset_of!(UvmGpuMappingAttributes, gpu_uuid);
                let stride = size_of::<UvmGpuMappingAttributes>();
                (
                    (0..p.gpu_attributes_count as usize)
                        .map(|i| base + i * stride)
                        .collect(),
                    offset_of!(UvmMapExternalAllocationParams, rm_ctrl_fd),
                )
            }
        };
        for &off in &uuids {
            let host = self.host_uuid(&NvUuid::from_bytes(&primary[off..]).map_err(abi_err)?)?;
            primary[off..off + NvUuid::SIZE].copy_from_slice(&host.uuid);
        }
        let raw = i32::from_le_bytes(primary[fd_offset..fd_offset + 4].try_into().unwrap());
        // Negative `rmCtrlFd` means "no RM client" and passes through.
        let fd_patch = if raw < 0 {
            None
        } else {
            Some(FdPatch {
                offset: fd_offset,
                fd: self.embedded_fd(fds, raw, FdClass::Frontend)?,
            })
        };
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch,
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        for &off in &uuids {
            staged.primary[off..off + NvUuid::SIZE]
                .copy_from_slice(&guest[off..off + NvUuid::SIZE]);
        }
        mem.write_bytes(addr, &staged.primary)?;
        Ok(ret)
    }

    /// `UVM_MM_INITIALIZE`. gVisor `uvm.go` `uvmMMInitialize`.
    fn uvm_mm_initialize<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        fds: &dyn GuestFdTable,
    ) -> Result<i32> {
        let primary = read_guest(mem, addr, UvmMmInitializeParams::SIZE)?;
        let p = UvmMmInitializeParams::from_bytes(&primary).map_err(abi_err)?;
        let uvm = self.embedded_entry(fds, p.uvm_fd, FdClass::Uvm)?;
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch: Some(FdPatch {
                offset: offset_of!(UvmMmInitializeParams, uvm_fd),
                fd: uvm.broker_fd,
            }),
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        // Sharing mode the guest never asked for makes the host answer NOTHING_TO_DO;
        // the guest expects the default first-initialize NV_OK.
        let status_off = offset_of!(UvmMmInitializeParams, rm_status);
        let status = &mut staged.primary[status_off..status_off + 4];
        let added = self
            .uvm_sharing_added
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&uvm.guest_fd);
        if added && u32::from_le_bytes((&*status).try_into().unwrap()) == c::NV_WARN_NOTHING_TO_DO {
            status.copy_from_slice(&0u32.to_le_bytes());
        }
        mem.write_bytes(addr, &staged.primary)?;
        Ok(ret)
    }

    /// `NV_ESC_RM_VID_HEAP_CONTROL`, `NVOS32_FUNCTION_ALLOC_SIZE` only. gVisor
    /// `frontend.go` `rmVidHeapControlCommon`, `frontend_unsafe.go`
    /// `rmVidHeapControlAllocSize`. `ALLOC_OS_DESCRIPTOR` needs guest page pinning.
    fn rm_vid_heap_control<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        len: usize,
        mem: &M,
    ) -> Result<i32> {
        exact_frontend_len(request, len, Nvos32Parameters::SIZE)?;
        let primary = read_guest(mem, addr, len)?;
        let p = Nvos32Parameters::from_bytes(&primary).map_err(abi_err)?;
        if p.function != c::NVOS32_FUNCTION_ALLOC_SIZE {
            return Err(PassthroughError::IoctlDenied {
                request: u64::from(p.function),
                required: crate::passthrough::CapabilityMask::NONE,
            });
        }
        // A zero `hMemory` (RM picks the handle) only checks the parent; handle 0 is never tracked.
        let h_memory_in = read_u64(&primary, c::NVOS32_ALLOC_SIZE_HMEMORY_OFFSET as usize) as u32;
        self.precheck_new_object(p.h_root.0, p.h_object_parent.0, h_memory_in)?;
        let address_off = c::NVOS32_ALLOC_SIZE_ADDRESS_OFFSET as usize;
        let address = read_u64(&primary, address_off);
        let nested = if address == 0 {
            None
        } else {
            Some((address_off, read_guest(mem, address, 8)?))
        };
        let mut staged = StagedIoctl {
            primary,
            nested,
            fd_patch: None,
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        let out = Nvos32Parameters::from_bytes(&staged.primary).map_err(abi_err)?;
        if out.status == 0 {
            let out_u32 = |off: u32| read_u64(&staged.primary, off as usize) as u32;
            let h_memory = out_u32(c::NVOS32_ALLOC_SIZE_HMEMORY_OFFSET);
            // Virtual ranges hold no memory; other placements count as VRAM (conservative).
            let bytes = if out_u32(c::NVOS32_ALLOC_SIZE_FLAGS_OFFSET)
                & c::NVOS32_ALLOC_FLAGS_VIRTUAL
                != 0
            {
                0
            } else {
                read_u64(&staged.primary, c::NVOS32_ALLOC_SIZE_SIZE_OFFSET as usize)
            };
            self.track_object(
                p.h_root.0,
                p.h_object_parent.0,
                h_memory,
                RmObjectKind::DeviceMemory { bytes },
            )?;
        }
        self.write_out(addr, mem, &staged, address)?;
        Ok(ret)
    }

    /// Dispatches `staged` and, when `ret >= 0`, copies the primary struct (and the nested
    /// struct, to `nested_addr`) back to the guest.
    fn finish<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        staged: &mut StagedIoctl,
        nested_addr: u64,
    ) -> Result<i32> {
        let ret = self.passthrough.dispatch_staged(fd, request, staged)?;
        if ret >= 0 {
            self.write_out(addr, mem, staged, nested_addr)?;
        }
        Ok(ret)
    }

    fn write_out<M: GuestMemory>(
        &self,
        addr: u64,
        mem: &M,
        staged: &StagedIoctl,
        nested_addr: u64,
    ) -> Result<()> {
        if let Some((_, nested)) = &staged.nested {
            mem.write_bytes(nested_addr, nested)?;
        }
        mem.write_bytes(addr, &staged.primary)
    }
}
