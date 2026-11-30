//! Stand-in NVIDIA driver that speaks the real RM layouts, and a rig that drives
//! `NvidiaProxy` against it the way a guest would.
//!
//! The driver knows three host GPUs; the rig assigns the middle one. It refuses any
//! pointer that does not land inside the block the broker staged, and records every
//! call, so a test can check what reached it.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::mem::offset_of;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuGetAttachedIdsParams, Nv0000CtrlGpuGetIdInfoParams,
    Nv0000CtrlGpuGetIdInfoV2Params, Nv0000CtrlGpuGetPciInfoParams,
    Nv0000CtrlGpuGetProbedIdsParamsV580, Nv0000CtrlGpuGetUuidFromGpuIdParams,
    Nv0000CtrlGpuGetUuidInfoParams, Nv0000CtrlSystemGetBuildVersionParams, Nv0080AllocParameters,
    NvIoctlCardInfo, NvPciInfo, Nvos00Parameters, Nvos21Parameters, Nvos54Parameters,
    Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{NvHandle, NvP64};
use rvisor_warden_gpu::nvidia::{GpuUuid, HostGpuConfig, IoctlCaller, NvidiaProxy};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, BrokerFdId, BrokerTransport, CapabilityMask, GuestMemory, PassthroughError,
    PassthroughFd, TransientMapId, TransientMapping,
};

pub const ARENA_BASE: u64 = 0x0000_7F00_0000_0000;
pub const ARENA_LEN: usize = 4 << 20;
/// Where the broker maps region extents.
pub const MAP_BASE: u64 = 0x0000_6000_0000_0000;
pub const MEM_BASE: u64 = 0x10_0000;
pub const MEM_LEN: usize = 0x2_0000;
/// Guest address of the ioctl block.
pub const A: u64 = MEM_BASE;
/// Guest address of the nested parameters.
pub const B: u64 = MEM_BASE + 0x1000;
/// Guest address of buffers the nested parameters point at.
pub const C: u64 = MEM_BASE + 0x8000;
pub const INVALID_ID: u32 = 0xFFFF_FFFF;
pub const NV_ERR_INVALID_ARGUMENT: u32 = 0x1F;
pub const NV_ERR_INVALID_POINTER: u32 = 0x3D;
pub const DRIVER_VERSION: &str = "580.196.11";

#[derive(Clone, Copy, Debug)]
pub struct HostGpu {
    pub gpu_id: u32,
    pub minor: u32,
    pub instance: u32,
    pub uuid: [u8; 16],
}

pub const HOST_GPUS: [HostGpu; 3] = [
    HostGpu {
        gpu_id: 0x100,
        minor: 0,
        instance: 0,
        uuid: [0x11; 16],
    },
    HostGpu {
        gpu_id: 0x300,
        minor: 3,
        instance: 1,
        uuid: [0xAA; 16],
    },
    HostGpu {
        gpu_id: 0x500,
        minor: 5,
        instance: 2,
        uuid: [0x55; 16],
    },
];
/// The host GPU the rig assigns.
pub const ASSIGNED: HostGpu = HOST_GPUS[1];

#[derive(Clone, Debug)]
pub struct Seen {
    pub fd: u32,
    pub request: u64,
    pub block: Vec<u8>,
}

type Hook = Box<dyn FnMut(u64, &mut [u8]) -> Option<i32> + Send>;
pub type MapEntry = (Vec<ExtentRun>, Prot, u64);

pub struct FakeRm {
    next_fd: AtomicU32,
    next_handle: AtomicU32,
    fds: Mutex<BTreeMap<u32, String>>,
    pub seen: Mutex<Vec<Seen>>,
    /// Device instances `NV01_DEVICE_0` was allocated with.
    pub devices: Mutex<Vec<u32>>,
    /// GPU ids `GPU_ATTACH_IDS` / `GPU_DETACH_IDS` / `ATTACH_GPUS_TO_FD` named.
    pub attached: Mutex<Vec<u32>>,
    /// Pointers handed to the driver that were not inside the staged block.
    pub stray_pointers: AtomicU32,
    /// Live broker mappings of region extents, by id.
    pub maps: Mutex<BTreeMap<u64, MapEntry>>,
    hook: Mutex<Option<Hook>>,
}

fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

pub fn u64_at(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn ids_into(buf: &mut [u8], ids: impl Iterator<Item = u32>) {
    let mut ids = ids.chain(std::iter::repeat(INVALID_ID));
    for slot in buf.as_chunks_mut::<4>().0 {
        *slot = ids.next().unwrap().to_le_bytes();
    }
}

/// The driver's text form of a UUID, `GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
pub fn uuid_string(uuid: &[u8; 16]) -> Vec<u8> {
    GpuUuid(*uuid).to_string().into_bytes()
}

impl FakeRm {
    pub fn new() -> Self {
        Self {
            next_fd: AtomicU32::new(500),
            next_handle: AtomicU32::new(0xC1D0_0001),
            fds: Mutex::new(BTreeMap::new()),
            seen: Mutex::new(Vec::new()),
            devices: Mutex::new(Vec::new()),
            attached: Mutex::new(Vec::new()),
            stray_pointers: AtomicU32::new(0),
            maps: Mutex::new(BTreeMap::new()),
            hook: Mutex::new(None),
        }
    }

    /// Block offset a driver-visible pointer names, if it lies in the staged block.
    fn deref(&self, buf: &[u8], ptr: u64, len: usize) -> Option<usize> {
        let off = ptr.checked_sub(ARENA_BASE).map(|o| o as usize);
        match off {
            Some(off) if off.checked_add(len).is_some_and(|end| end <= buf.len()) => Some(off),
            _ => {
                self.stray_pointers.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// `NV_ESC_RM_ALLOC`; an `NVOS21` block has no parameters here.
    fn rm_alloc(&self, buf: &mut [u8], os64: bool) -> u32 {
        let p = if os64 {
            Nvos64Parameters::from_bytes(buf).unwrap()
        } else {
            Nvos64Parameters::from_bytes(&[&buf[..16], &[0; 32]].concat()).unwrap()
        };
        let class = if p.h_class == 0 || p.h_class == 1 {
            c::NV01_ROOT_CLIENT.raw()
        } else {
            p.h_class
        };
        if class == c::NV01_DEVICE_0.raw() {
            let Some(at) = self.deref(buf, p.p_alloc_parms.0, Nv0080AllocParameters::SIZE) else {
                return NV_ERR_INVALID_POINTER;
            };
            let dev = Nv0080AllocParameters::from_bytes(&buf[at..]).unwrap();
            if !HOST_GPUS.iter().any(|g| g.instance == dev.device_id) {
                return NV_ERR_INVALID_ARGUMENT;
            }
            self.devices.lock().unwrap().push(dev.device_id);
        } else if p.p_alloc_parms.0 != 0 && self.deref(buf, p.p_alloc_parms.0, 1).is_none() {
            return NV_ERR_INVALID_POINTER;
        }
        if p.p_rights_requested.0 != 0 && self.deref(buf, p.p_rights_requested.0, 4).is_none() {
            return NV_ERR_INVALID_POINTER;
        }
        if p.h_object_new.0 == 0 {
            let h = self.next_handle.fetch_add(1, Ordering::Relaxed);
            put_u32(buf, offset_of!(Nvos64Parameters, h_object_new), h);
        }
        put_u32(buf, offset_of!(Nvos64Parameters, h_class), class);
        0
    }

    fn rm_control(&self, buf: &mut [u8]) -> u32 {
        let p = Nvos54Parameters::from_bytes(buf).unwrap();
        let size = p.params_size as usize;
        if size == 0 {
            return 0;
        }
        let Some(at) = self.deref(buf, p.params.0, size) else {
            return NV_ERR_INVALID_POINTER;
        };
        let host = |id: u32| HOST_GPUS.iter().find(|g| g.gpu_id == id);
        match p.cmd {
            c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS => {
                let ids = offset_of!(Nv0000CtrlGpuGetProbedIdsParamsV580, excluded_gpu_ids);
                ids_into(&mut buf[at..at + ids], HOST_GPUS.iter().map(|g| g.gpu_id));
                ids_into(&mut buf[at + ids..at + 2 * ids], std::iter::empty());
            }
            c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS => ids_into(
                &mut buf[at..at + Nv0000CtrlGpuGetAttachedIdsParams::SIZE],
                HOST_GPUS.iter().map(|g| g.gpu_id),
            ),
            c::NV0000_CTRL_CMD_GPU_ATTACH_IDS | c::NV0000_CTRL_CMD_GPU_DETACH_IDS => {
                let ids = buf[at..at + 128].as_chunks::<4>().0;
                let mut seen = self.attached.lock().unwrap();
                seen.extend(ids.iter().map(|b| u32::from_le_bytes(*b)));
            }
            c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 => {
                let mut q = Nv0000CtrlGpuGetIdInfoV2Params::from_bytes(&buf[at..]).unwrap();
                let Some(g) = host(q.gpu_id) else {
                    return NV_ERR_INVALID_ARGUMENT;
                };
                (q.device_instance, q.gpu_instance, q.board_id) = (g.instance, g.instance, 0xB0);
                q.write_bytes(&mut buf[at..]).unwrap();
            }
            c::NV0000_CTRL_CMD_GPU_GET_ID_INFO => {
                let mut q = Nv0000CtrlGpuGetIdInfoParams::from_bytes(&buf[at..]).unwrap();
                let Some(g) = host(q.gpu_id) else {
                    return NV_ERR_INVALID_ARGUMENT;
                };
                if q.sz_name.0 != 0 {
                    self.stray_pointers.fetch_add(1, Ordering::Relaxed);
                }
                (q.device_instance, q.gpu_instance, q.board_id) = (g.instance, g.instance, 0xB0);
                q.write_bytes(&mut buf[at..]).unwrap();
            }
            c::NV0000_CTRL_CMD_GPU_GET_PCI_INFO => {
                let mut q = Nv0000CtrlGpuGetPciInfoParams::from_bytes(&buf[at..]).unwrap();
                let Some(g) = host(q.gpu_id) else {
                    return NV_ERR_INVALID_ARGUMENT;
                };
                (q.domain, q.bus, q.slot) = (0, 0x10 + g.minor as u16, 0);
                q.write_bytes(&mut buf[at..]).unwrap();
            }
            c::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => {
                let mut q = Nv0000CtrlGpuGetUuidFromGpuIdParams::from_bytes(&buf[at..]).unwrap();
                let Some(g) = host(q.gpu_id) else {
                    return NV_ERR_INVALID_ARGUMENT;
                };
                let s = uuid_string(&g.uuid);
                q.gpu_uuid[..s.len()].copy_from_slice(&s);
                q.uuid_str_len = s.len() as u32;
                q.write_bytes(&mut buf[at..]).unwrap();
            }
            c::NV0000_CTRL_CMD_GPU_GET_UUID_INFO => {
                let mut q = Nv0000CtrlGpuGetUuidInfoParams::from_bytes(&buf[at..]).unwrap();
                let Some(g) = HOST_GPUS
                    .iter()
                    .find(|g| q.gpu_uuid.starts_with(&uuid_string(&g.uuid)))
                else {
                    return NV_ERR_INVALID_ARGUMENT;
                };
                (q.gpu_id, q.device_instance, q.subdevice_instance) = (g.gpu_id, g.instance, 0);
                q.write_bytes(&mut buf[at..]).unwrap();
            }
            c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION => {
                let q = Nv0000CtrlSystemGetBuildVersionParams::from_bytes(&buf[at..]).unwrap();
                let len = q.size_of_strings as usize;
                let strings = [
                    (q.p_driver_version_buffer, &b"580.196.11\0"[..]),
                    (q.p_version_buffer, b"rel/gpu_drv\0"),
                    (q.p_title_buffer, b"NVIDIA\0"),
                ];
                for (ptr, s) in strings {
                    if ptr.0 == 0 {
                        continue;
                    }
                    let Some(dst) = self.deref(buf, ptr.0, len) else {
                        return NV_ERR_INVALID_POINTER;
                    };
                    let n = s.len().min(len);
                    buf[dst..dst + n].copy_from_slice(&s[..n]);
                }
            }
            // Lists: every element's second word becomes its first plus 0x100.
            c::NV2080_CTRL_CMD_GR_GET_INFO | c::NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST => {
                let count = u32_at(buf, at) as usize;
                let (elem, ptrs): (usize, &[usize]) = if p.cmd == c::NV2080_CTRL_CMD_GR_GET_INFO {
                    (8, &[8])
                } else {
                    (4, &[8, 16])
                };
                for &field in ptrs {
                    let ptr = u64_at(buf, at + field);
                    if ptr == 0 {
                        continue;
                    }
                    let Some(list) = self.deref(buf, ptr, count * elem) else {
                        return NV_ERR_INVALID_POINTER;
                    };
                    for i in 0..count {
                        let e = list + i * elem;
                        let v = u32_at(buf, e) + 0x100;
                        put_u32(buf, e + elem - 4, v);
                    }
                }
            }
            _ => {}
        }
        0
    }

    fn card_info(&self, buf: &mut [u8]) {
        buf.fill(0);
        for (slot, g) in HOST_GPUS.iter().enumerate() {
            let card = NvIoctlCardInfo {
                valid: 1,
                pci_info: NvPciInfo {
                    bus: 0x10 + g.minor as u8,
                    vendor_id: 0x10DE,
                    device_id: 0x2B85,
                    ..Default::default()
                },
                gpu_id: g.gpu_id,
                minor_number: g.minor,
                ..Default::default()
            };
            card.write_bytes(&mut buf[slot * NvIoctlCardInfo::SIZE..])
                .unwrap();
        }
    }
}

impl BrokerTransport for FakeRm {
    fn open_device(&self, path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let fd = self.next_fd.fetch_add(1, Ordering::Relaxed);
        self.fds.lock().unwrap().insert(fd, path.into());
        Ok(BrokerFdId(fd))
    }
    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.fds.lock().unwrap().remove(&fd.0);
        Ok(())
    }
    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        _arena_offset: u64,
        buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        self.seen.lock().unwrap().push(Seen {
            fd: fd.0,
            request,
            block: buf.to_vec(),
        });
        if let Some(hook) = self.hook.lock().unwrap().as_mut()
            && let Some(ret) = hook(request, buf)
        {
            return Ok(ret);
        }
        let uvm =
            self.fds.lock().unwrap().get(&fd.0).map(String::as_str) == Some("/dev/nvidia-uvm");
        if uvm {
            return Ok(0);
        }
        let (status_off, status) = match (request & 0xFF) as u32 {
            c::NV_ESC_RM_ALLOC if (request >> 16) & 0x3FFF == 48 => (
                offset_of!(Nvos64Parameters, status),
                self.rm_alloc(buf, true),
            ),
            c::NV_ESC_RM_ALLOC => (
                offset_of!(Nvos21Parameters, status),
                self.rm_alloc(buf, false),
            ),
            c::NV_ESC_RM_CONTROL => (offset_of!(Nvos54Parameters, status), self.rm_control(buf)),
            c::NV_ESC_RM_FREE => (offset_of!(Nvos00Parameters, status), 0),
            c::NV_ESC_CARD_INFO => {
                self.card_info(buf);
                return Ok(0);
            }
            c::NV_ESC_ATTACH_GPUS_TO_FD => {
                let ids = buf.as_chunks::<4>().0;
                let mut seen = self.attached.lock().unwrap();
                seen.extend(ids.iter().map(|b| u32::from_le_bytes(*b)));
                return Ok(0);
            }
            _ => return Ok(0),
        };
        put_u32(buf, status_off, status);
        Ok(0)
    }
    fn import_fd(&self, _: u32) -> Result<BrokerFdId, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused".into()))
    }
    fn export_fd(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused".into()))
    }
    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        self.map_transient_runs(&[extent], prot)
    }
    fn map_transient_runs(
        &self,
        extents: &[ExtentRun],
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        if extents.is_empty() {
            return Err(PassthroughError::InvalidArgument(
                "map_transient_runs requires at least one extent".into(),
            ));
        }
        let mut maps = self.maps.lock().unwrap();
        let id = maps.keys().last().map_or(1, |k| k + 1);
        let broker_va = MAP_BASE + id * 0x1000_0000;
        let total_len: u64 = extents.iter().map(|e| e.len).sum();
        maps.insert(id, (extents.to_vec(), prot, broker_va));
        Ok(TransientMapping {
            id: TransientMapId(id),
            broker_va,
            len: total_len,
        })
    }
    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.maps.lock().unwrap().remove(&id.0);
        Ok(())
    }
    fn arm_poll(&self, _: BrokerFdId, _: u32) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn take_poll_latch(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(0)
    }
    fn arena_base(&self) -> u64 {
        ARENA_BASE
    }
    fn arena_capacity(&self) -> usize {
        ARENA_LEN
    }
}

/// What a real-layout `NV_ESC_RM_ALLOC` left in guest memory.
#[derive(Debug)]
pub struct Alloc {
    pub ret: Result<i32, PassthroughError>,
    pub out: Nvos64Parameters,
    pub params: Vec<u8>,
}

impl Alloc {
    /// The new handle of an allocation the driver accepted.
    pub fn handle(&self) -> u32 {
        assert_eq!(self.ret, Ok(0));
        assert_eq!(self.out.status, 0);
        self.out.h_object_new.0
    }
}

/// What a real-layout `NV_ESC_RM_CONTROL` left in guest memory.
#[derive(Debug)]
pub struct Control {
    pub ret: Result<i32, PassthroughError>,
    pub out: Nvos54Parameters,
    pub params: Vec<u8>,
}

impl Control {
    pub fn ok(self) -> Vec<u8> {
        assert_eq!(self.ret, Ok(0));
        assert_eq!(self.out.status, 0, "control 0x{:x}", self.out.cmd);
        self.params
    }
}

pub struct Rig {
    pub proxy: NvidiaProxy<FakeRm>,
    pub mem: AtomicGuestMemory,
    pub ctl: PassthroughFd,
    pub gpu: PassthroughFd,
    pub uvm: PassthroughFd,
}

pub fn nv_iowr(nr: u32, size: usize) -> u64 {
    (3u64 << 30) | ((size as u64) << 16) | (u64::from(c::NV_IOCTL_MAGIC) << 8) | u64::from(nr)
}

impl Rig {
    pub fn new() -> Self {
        Self::with(CapabilityMask::DEFAULT_COMPUTE, DRIVER_VERSION)
    }

    pub fn with(caps: CapabilityMask, version: &str) -> Self {
        Self::configured(caps, version, |_| {})
    }

    /// [`Rig::with`] with the GPU config edited by `edit`.
    pub fn configured(
        caps: CapabilityMask,
        version: &str,
        edit: impl FnOnce(&mut HostGpuConfig),
    ) -> Self {
        let mut gpu = HostGpuConfig {
            host_minor: ASSIGNED.minor,
            host_gpu_id: ASSIGNED.gpu_id,
            pci_domain: 0,
            pci_bus: 0x13,
            pci_slot: 0,
            pci_function: 0,
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2B85,
            model_name: "test-gpu".into(),
            driver_version: version.into(),
            uuid: GpuUuid(ASSIGNED.uuid),
            total_vram_bytes: 32 << 30,
            mig_slice: None,
            guest_uuid: None,
            guest_pci: None,
        };
        edit(&mut gpu);
        let proxy =
            NvidiaProxy::with_driver_version_str(FakeRm::new(), vec![gpu], caps, version, false)
                .unwrap();
        let ctl = proxy.open_ctl(2).unwrap();
        let gpu = proxy.open_gpu(0, 2).unwrap();
        let uvm = proxy.open_uvm(2).unwrap();
        Self {
            proxy,
            mem: AtomicGuestMemory::new(MEM_BASE, MEM_LEN),
            ctl,
            gpu,
            uvm,
        }
    }

    pub fn driver(&self) -> &FakeRm {
        self.proxy.passthrough().broker()
    }

    /// Overrides the driver for calls the hook answers with `Some(ret)`.
    pub fn hook(&self, f: impl FnMut(u64, &mut [u8]) -> Option<i32> + Send + 'static) {
        *self.driver().hook.lock().unwrap() = Some(Box::new(f));
    }

    pub fn last_seen(&self) -> Seen {
        self.driver().seen.lock().unwrap().last().cloned().unwrap()
    }

    pub fn dispatched(&self) -> u64 {
        self.proxy.passthrough().dispatched_ioctl_count()
    }

    pub fn virtual_gpu_id(&self) -> u32 {
        self.proxy.assigned_gpus()[0].virtual_gpu_id
    }

    pub fn put(&self, addr: u64, bytes: &[u8]) {
        self.mem.write_bytes(addr, bytes).unwrap();
    }

    pub fn get(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        self.mem.read_bytes(addr, &mut buf).unwrap();
        buf
    }

    pub fn ioctl(
        &self,
        fd: &PassthroughFd,
        request: u64,
        len: usize,
    ) -> Result<i32, PassthroughError> {
        self.proxy
            .ioctl(IoctlCaller::Guest, fd.guest_fd, request, A, len, &self.mem)
    }

    /// `NV_ESC_RM_ALLOC` (NVOS64) on the control node, as the real userspace issues
    /// it: `paramsSize` 0, parameters (if any) at [`B`].
    pub fn alloc(
        &self,
        root: u32,
        parent: u32,
        new: u32,
        class: u32,
        params: Option<&[u8]>,
    ) -> Alloc {
        let p = Nvos64Parameters {
            h_root: NvHandle(root),
            h_object_parent: NvHandle(parent),
            h_object_new: NvHandle(new),
            h_class: class,
            p_alloc_parms: NvP64(if params.is_some() { B } else { 0 }),
            ..Default::default()
        };
        self.put(A, &p.to_bytes());
        let len = params.map_or(0, <[u8]>::len);
        if let Some(params) = params {
            self.put(B, params);
        }
        let ret = self.ioctl(&self.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, 48), 48);
        Alloc {
            ret,
            out: Nvos64Parameters::from_bytes(&self.get(A, 48)).unwrap(),
            params: self.get(B, len),
        }
    }

    /// `NV_ESC_RM_CONTROL` on the control node with `params` at [`B`].
    pub fn control(&self, client: u32, object: u32, cmd: u32, params: &[u8]) -> Control {
        let p = Nvos54Parameters {
            h_client: NvHandle(client),
            h_object: NvHandle(object),
            cmd,
            flags: 0,
            params: NvP64(if params.is_empty() { 0 } else { B }),
            params_size: params.len() as u32,
            status: 0,
        };
        self.put(A, &p.to_bytes());
        self.put(B, params);
        let ret = self.ioctl(&self.ctl, nv_iowr(c::NV_ESC_RM_CONTROL, 32), 32);
        Control {
            ret,
            out: Nvos54Parameters::from_bytes(&self.get(A, 32)).unwrap(),
            params: self.get(B, params.len()),
        }
    }

    /// `NV_ESC_RM_FREE`; returns the ioctl result and the status left in guest memory.
    pub fn free(&self, root: u32, object: u32) -> (Result<i32, PassthroughError>, u32) {
        let p = Nvos00Parameters {
            h_root: NvHandle(root),
            h_object_parent: NvHandle(0),
            h_object_old: NvHandle(object),
            status: 0,
        };
        self.put(A, &p.to_bytes());
        let ret = self.ioctl(&self.ctl, nv_iowr(c::NV_ESC_RM_FREE, 16), 16);
        let out = Nvos00Parameters::from_bytes(&self.get(A, 16)).unwrap();
        (ret, out.status)
    }

    /// A root client, as `NV01_ROOT` with all handles zero.
    pub fn client(&self) -> u32 {
        self.alloc(0, 0, 0, 0, Some(&[0; 4])).handle()
    }
}

/// `true` if any 8-byte window of `buf` is an address inside the broker arena.
pub fn leaks_broker_address(buf: &[u8]) -> bool {
    buf.windows(8).any(|w| {
        let v = u64::from_le_bytes(w.try_into().unwrap());
        (ARENA_BASE..ARENA_BASE + ARENA_LEN as u64).contains(&v)
    })
}

pub fn ids_of(buf: &[u8]) -> Vec<u32> {
    buf.as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .filter(|&id| id != INVALID_ID)
        .collect()
}
