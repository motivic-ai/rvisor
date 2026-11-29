#![forbid(unsafe_code)]

//! Struct-embedded descriptor and nested-pointer translation for the NVIDIA RM/UVM
//! ioctls ported from gVisor nvproxy, against a fake real-layout driver.
//!
//! For every handler: guest fds become broker fds of the right class, unknown or
//! foreign fds fail before the broker, the driver never sees a guest fd number or
//! guest pointer, guest output never carries broker fds, broker addresses or host
//! UUIDs, and `_IOC_SIZE` / lengths are checked.

use std::collections::BTreeMap;
use std::mem::offset_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlOsUnixExportObjectToFdParams, Nv0005AllocParameters, NvIoctlAllocOsEvent,
    NvIoctlCardInfo, NvIoctlNvos02ParametersWithFd, NvIoctlNvos33ParametersWithFd,
    NvIoctlRegisterFd, NvIoctlXfer, NvPciInfo, Nvos02Parameters, Nvos21Parameters,
    Nvos32Parameters, Nvos33Parameters, Nvos54Parameters, Nvos55Parameters, Nvos64Parameters,
    UvmMapExternalAllocationParams, UvmMmInitializeParams, UvmRegisterChannelParams,
    UvmRegisterGpuParams, UvmRegisterGpuVaspaceParams,
};
use rvisor_warden_gpu::abi::{NvHandle, NvP64, NvUuid};
use rvisor_warden_gpu::nvidia::{
    DeniedCall, GpuUuid, HostGpuConfig, IoctlCaller, MigSliceAssignment, NvidiaProxy,
    UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE, UVM_INITIALIZE, UvmInitializeParams,
};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, BrokerFdId, BrokerTransport, CapabilityMask, GuestMemory, PassthroughError,
    PassthroughFd, TransientMapId, TransientMapping,
};

const ARENA_BASE: u64 = 0x0000_7F00_0000_0000;
const MEM_BASE: u64 = 0x10_0000;
const A: u64 = MEM_BASE; // primary struct
const B: u64 = MEM_BASE + 0x4000; // nested struct
const HOST_UUID: [u8; 16] = [0xAA; 16];
const MIG_UUID: [u8; 16] = [0xBB; 16];
const CLIENT: u32 = 0xC1;
const DEVICE: u32 = 0xD1;

type Respond = Box<dyn FnMut(u64, &mut [u8]) -> i32 + Send>;

/// Real-layout NVIDIA driver stand-in that records exactly what it was handed.
struct FakeDriver {
    next_fd: AtomicU32,
    fds: Mutex<BTreeMap<u32, String>>,
    seen: Mutex<Vec<(u32, u64, Vec<u8>)>>,
    respond: Mutex<Respond>,
}

impl FakeDriver {
    fn new() -> Self {
        Self {
            next_fd: AtomicU32::new(500),
            fds: Mutex::new(BTreeMap::new()),
            seen: Mutex::new(Vec::new()),
            respond: Mutex::new(Box::new(|_, _| 0)),
        }
    }
}

impl BrokerTransport for FakeDriver {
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
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        self.seen
            .lock()
            .unwrap()
            .push((fd.0, request, param_buf.to_vec()));
        Ok((self.respond.lock().unwrap())(request, param_buf))
    }
    fn import_fd(&self, _: u32) -> Result<BrokerFdId, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused".into()))
    }
    fn export_fd(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused".into()))
    }
    fn map_transient(&self, _: ExtentRun, _: Prot) -> Result<TransientMapping, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused".into()))
    }
    fn unmap_transient(&self, _: TransientMapId) -> Result<(), PassthroughError> {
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
        4 * 1024 * 1024
    }
}

struct Rig {
    proxy: NvidiaProxy<FakeDriver>,
    mem: AtomicGuestMemory,
    ctl: PassthroughFd,
    gpu: PassthroughFd,
    uvm: PassthroughFd,
}

impl Rig {
    fn new() -> Self {
        let gpu = HostGpuConfig {
            host_minor: 3,
            host_gpu_id: 0x300,
            pci_domain: 0,
            pci_bus: 0x13,
            pci_slot: 0,
            pci_function: 0,
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2330,
            model_name: "test-gpu".into(),
            driver_version: "620.70.10".into(),
            uuid: GpuUuid(HOST_UUID),
            total_vram_bytes: 1 << 34,
            mig_slice: Some(MigSliceAssignment {
                gi_id: 1,
                ci_id: 0,
                gi_cap_minor: 20,
                ci_cap_minor: 21,
                slice_profile: "1g.10gb".into(),
                mig_uuid: GpuUuid(MIG_UUID),
                memory_bytes: 1 << 33,
            }),
            guest_uuid: None,
            guest_pci: None,
        };
        let proxy = NvidiaProxy::with_driver_version_str(
            FakeDriver::new(),
            vec![gpu],
            CapabilityMask::DEFAULT_COMPUTE,
            "620.70.10",
            false,
        )
        .unwrap();
        let ctl = proxy.open_ctl(2).unwrap();
        let gpu = proxy.open_gpu(0, 2).unwrap();
        let uvm = proxy.open_uvm(2).unwrap();
        proxy.with_object_tree_mut(|t| {
            t.create_client(RmClientHandle(CLIENT)).unwrap();
            t.alloc_object(
                RmClientHandle(CLIENT),
                RmObjectHandle(CLIENT),
                RmObjectHandle(DEVICE),
                RmObjectKind::Device {
                    virtual_gpu_index: 0,
                },
            )
            .unwrap();
        });
        Self {
            proxy,
            mem: AtomicGuestMemory::new(MEM_BASE, 0x8000),
            ctl,
            gpu,
            uvm,
        }
    }

    fn driver(&self) -> &FakeDriver {
        self.proxy.passthrough().broker()
    }

    fn respond(&self, f: impl FnMut(u64, &mut [u8]) -> i32 + Send + 'static) {
        *self.driver().respond.lock().unwrap() = Box::new(f);
    }

    fn last_seen(&self) -> (u32, u64, Vec<u8>) {
        self.driver().seen.lock().unwrap().last().cloned().unwrap()
    }

    fn dispatched(&self) -> u64 {
        self.proxy.passthrough().dispatched_ioctl_count()
    }

    fn put(&self, addr: u64, bytes: &[u8]) {
        self.mem.write_bytes(addr, bytes).unwrap();
    }

    fn get(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        self.mem.read_bytes(addr, &mut buf).unwrap();
        buf
    }

    fn ioctl(&self, fd: &PassthroughFd, request: u64, len: usize) -> Result<i32, PassthroughError> {
        self.proxy
            .ioctl(IoctlCaller::Guest, fd.guest_fd, request, A, len, &self.mem)
    }

    fn broker_fd_of(&self, fd: &PassthroughFd) -> i32 {
        fd.broker_fd.0 as i32
    }
}

fn nv_iowr(nr: u32, size: usize) -> u64 {
    (3u64 << 30) | ((size as u64) << 16) | (u64::from(c::NV_IOCTL_MAGIC) << 8) | u64::from(nr)
}

fn i32_at(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn u64_at(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn put_i32(buf: &mut [u8], off: usize, v: i32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// `true` if any 4-byte window of `buf` equals a broker fd or any 8-byte window lands
/// inside the broker arena.
fn leaks_broker_values(buf: &[u8], broker_fds: &[i32]) -> bool {
    let fd_hit = buf
        .windows(4)
        .any(|w| broker_fds.contains(&i32::from_le_bytes(w.try_into().unwrap())));
    let va_hit = buf.windows(8).any(|w| {
        let v = u64::from_le_bytes(w.try_into().unwrap());
        (ARENA_BASE..ARENA_BASE + (4 << 20)).contains(&v)
    });
    fd_hit || va_hit
}

#[test]
fn register_fd_translates_ctl_fd_and_rejects_unknown_foreign_and_wrong_kind() {
    let rig = Rig::new();
    let req = nv_iowr(c::NV_ESC_REGISTER_FD, NvIoctlRegisterFd::SIZE);
    let reg = |fd: i32| NvIoctlRegisterFd { ctl_fd: fd }.to_bytes();

    rig.put(A, &reg(rig.ctl.guest_fd.0 as i32));
    assert_eq!(rig.ioctl(&rig.gpu, req, 4).unwrap(), 0);
    let (fd, seen_req, seen) = rig.last_seen();
    assert_eq!((fd, seen_req), (rig.gpu.broker_fd.0, req));
    assert_eq!(i32_at(&seen, 0), rig.broker_fd_of(&rig.ctl));
    assert_eq!(i32_at(&rig.get(A, 4), 0), rig.ctl.guest_fd.0 as i32);

    // A foreign sandbox's descriptor number is unknown here.
    let other = Rig::new();
    let _extra = other.proxy.open_ctl(2).unwrap();
    let foreign = other.proxy.open_ctl(2).unwrap().guest_fd.0 as i32;
    let before = rig.dispatched();
    for bad in [
        9999,
        -1,
        foreign,
        rig.uvm.guest_fd.0 as i32,
        rig.gpu.guest_fd.0 as i32,
    ] {
        rig.put(A, &reg(bad));
        assert!(rig.ioctl(&rig.gpu, req, 4).is_err(), "ctl_fd {bad}");
    }
    // Length and `_IOC_SIZE` must equal the struct size.
    rig.put(A, &reg(rig.ctl.guest_fd.0 as i32));
    for (r, len) in [(req, 8), (nv_iowr(c::NV_ESC_REGISTER_FD, 8), 4)] {
        assert!(matches!(
            rig.ioctl(&rig.gpu, r, len),
            Err(PassthroughError::ValidationFailed(_) | PassthroughError::ParamTooLarge { .. })
        ));
    }
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn os_event_alloc_and_free_translate_fd_and_restore_guest_value() {
    let rig = Rig::new();
    let fd_off = offset_of!(NvIoctlAllocOsEvent, fd);
    let status_off = offset_of!(NvIoctlAllocOsEvent, status);
    rig.respond(move |_, buf| {
        put_i32(buf, status_off, 0x1234);
        0
    });
    let ctl_broker = rig.broker_fd_of(&rig.ctl);
    for nr in [c::NV_ESC_ALLOC_OS_EVENT, c::NV_ESC_FREE_OS_EVENT] {
        let p = NvIoctlAllocOsEvent {
            h_client: NvHandle(CLIENT),
            h_device: NvHandle(DEVICE),
            fd: rig.ctl.guest_fd.0,
            status: 0,
        };
        rig.put(A, &p.to_bytes());
        rig.ioctl(&rig.ctl, nv_iowr(nr, 16), 16).unwrap();
        assert_eq!(i32_at(&rig.last_seen().2, fd_off), ctl_broker);
        let out = rig.get(A, 16);
        assert_eq!(i32_at(&out, fd_off), rig.ctl.guest_fd.0 as i32);
        assert_eq!(i32_at(&out, status_off), 0x1234);
        assert!(!leaks_broker_values(&out, &[ctl_broker]));
    }
    let p = NvIoctlAllocOsEvent {
        fd: rig.uvm.guest_fd.0,
        ..Default::default()
    };
    rig.put(A, &p.to_bytes());
    assert!(
        rig.ioctl(&rig.ctl, u64::from(c::NV_ESC_ALLOC_OS_EVENT), 16)
            .is_err()
    );
}

#[test]
fn rm_alloc_memory_system_translates_fd_local_clobbers_it_and_os_descriptor_fails_closed() {
    let rig = Rig::new();
    let fd_off = offset_of!(NvIoctlNvos02ParametersWithFd, fd);
    let req = nv_iowr(
        c::NV_ESC_RM_ALLOC_MEMORY,
        NvIoctlNvos02ParametersWithFd::SIZE,
    );
    let alloc = |class: u32, new: u32, fd: i32| NvIoctlNvos02ParametersWithFd {
        params: Nvos02Parameters {
            h_root: NvHandle(CLIENT),
            h_object_parent: NvHandle(DEVICE),
            h_object_new: NvHandle(new),
            h_class: class,
            limit: 0xFFFF,
            ..Default::default()
        },
        fd,
    };

    let map_fd = rig.proxy.open_gpu(0, 2).unwrap();
    rig.put(
        A,
        &alloc(c::NV01_MEMORY_SYSTEM.raw(), 0x51, map_fd.guest_fd.0 as i32).to_bytes(),
    );
    rig.ioctl(&rig.ctl, req, 56).unwrap();
    assert_eq!(
        i32_at(&rig.last_seen().2, fd_off),
        map_fd.broker_fd.0 as i32
    );
    assert_eq!(i32_at(&rig.get(A, 56), fd_off), map_fd.guest_fd.0 as i32);

    rig.put(
        A,
        &alloc(c::NV01_MEMORY_LOCAL_USER.raw(), 0x52, 1234).to_bytes(),
    );
    rig.ioctl(&rig.ctl, req, 56).unwrap();
    assert_eq!(i32_at(&rig.last_seen().2, fd_off), -1);
    assert_eq!(i32_at(&rig.get(A, 56), fd_off), 1234);
    rig.proxy.with_object_tree(|t| {
        let c = RmClientHandle(CLIENT);
        assert!(t.get(c, RmObjectHandle(0x51)).is_some());
        assert_eq!(
            t.get(c, RmObjectHandle(0x52)).unwrap().kind,
            RmObjectKind::DeviceMemory { bytes: 0x10000 }
        );
    });

    let before = rig.dispatched();
    // OS descriptors need guest page pinning; unknown clients and duplicates are refused.
    let os_desc = 0x0000_0071;
    for p in [
        alloc(os_desc, 0x53, -1),
        alloc(c::NV01_MEMORY_LOCAL_USER.raw(), 0x52, -1),
        NvIoctlNvos02ParametersWithFd {
            params: Nvos02Parameters {
                h_root: NvHandle(0xDEAD),
                ..alloc(c::NV01_MEMORY_LOCAL_USER.raw(), 0x54, -1).params
            },
            fd: -1,
        },
        alloc(c::NV01_MEMORY_SYSTEM.raw(), 0x55, rig.uvm.guest_fd.0 as i32),
    ] {
        rig.put(A, &p.to_bytes());
        assert!(rig.ioctl(&rig.ctl, req, 56).is_err());
    }
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn rm_map_memory_translates_fd_and_passes_driver_output() {
    let rig = Rig::new();
    let fd_off = offset_of!(NvIoctlNvos33ParametersWithFd, fd);
    let lin_off = offset_of!(NvIoctlNvos33ParametersWithFd, params)
        + offset_of!(Nvos33Parameters, p_linear_address);
    rig.respond(move |_, buf| {
        buf[lin_off..lin_off + 8].copy_from_slice(&0x1000u64.to_le_bytes());
        0
    });
    let map_fd = rig.proxy.open_gpu(0, 2).unwrap();
    let p = NvIoctlNvos33ParametersWithFd {
        params: Nvos33Parameters {
            h_client: NvHandle(CLIENT),
            h_device: NvHandle(DEVICE),
            h_memory: NvHandle(0x51),
            length: 0x1000,
            ..Default::default()
        },
        fd: map_fd.guest_fd.0 as i32,
    };
    rig.put(A, &p.to_bytes());
    rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_MAP_MEMORY, 56), 56)
        .unwrap();
    assert_eq!(
        i32_at(&rig.last_seen().2, fd_off),
        map_fd.broker_fd.0 as i32
    );
    let out = rig.get(A, 56);
    assert_eq!(i32_at(&out, fd_off), map_fd.guest_fd.0 as i32);
    assert_eq!(u64_at(&out, lin_off), 0x1000);
    assert!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_MAP_MEMORY, 48), 56)
            .is_err()
    );
}

#[test]
fn rm_dup_object_requires_known_clients_and_tracks_the_dup() {
    let rig = Rig::new();
    let dup = |src: u32| Nvos55Parameters {
        h_client: NvHandle(CLIENT),
        h_parent: NvHandle(DEVICE),
        h_object: NvHandle(0x77),
        h_client_src: NvHandle(CLIENT),
        h_object_src: NvHandle(src),
        flags: 0,
        status: 0,
    };
    rig.put(A, &dup(0x4444).to_bytes());
    assert!(
        rig.ioctl(&rig.ctl, u64::from(c::NV_ESC_RM_DUP_OBJECT), 28)
            .is_err()
    );
    rig.put(A, &dup(DEVICE).to_bytes());
    rig.ioctl(&rig.ctl, u64::from(c::NV_ESC_RM_DUP_OBJECT), 28)
        .unwrap();
    assert!(rig.proxy.with_object_tree(|t| {
        t.get(RmClientHandle(CLIENT), RmObjectHandle(0x77))
            .is_some()
    }));
    // The same handle again is a duplicate.
    assert!(
        rig.ioctl(&rig.ctl, u64::from(c::NV_ESC_RM_DUP_OBJECT), 28)
            .is_err()
    );
}

#[test]
fn rm_control_relocates_nested_params_and_translates_os_unix_fd_controls() {
    let rig = Rig::new();
    let req = nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    let params_off = offset_of!(Nvos54Parameters, params);
    let fd_in_nested = offset_of!(Nv0000CtrlOsUnixExportObjectToFdParams, fd);
    rig.respond(move |_, buf| {
        // Write output through the pointer the driver was given.
        let nested = (u64_at(buf, 16) - ARENA_BASE) as usize;
        buf[nested..nested + 4].copy_from_slice(&7u32.to_le_bytes());
        0
    });
    let ctl54 = |cmd: u32, size: usize| Nvos54Parameters {
        h_client: NvHandle(CLIENT),
        h_object: NvHandle(CLIENT),
        cmd,
        flags: 0,
        params: NvP64(B),
        params_size: size as u32,
        status: 0,
    };

    let export = Nv0000CtrlOsUnixExportObjectToFdParams {
        fd: rig.ctl.guest_fd.0 as i32,
        ..Default::default()
    };
    rig.put(B, &export.to_bytes());
    rig.put(
        A,
        &ctl54(c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD, 24).to_bytes(),
    );
    rig.ioctl(&rig.ctl, req, 32).unwrap();
    let seen = rig.last_seen().2;
    assert_eq!(
        u64_at(&seen, params_off),
        ARENA_BASE + 64,
        "pointer is relocated"
    );
    assert_eq!(i32_at(&seen, 64 + fd_in_nested), rig.broker_fd_of(&rig.ctl));
    let out = rig.get(A, 32);
    assert_eq!(u64_at(&out, params_off), B, "guest pointer is restored");
    let nested_out = rig.get(B, 24);
    assert_eq!(i32_at(&nested_out, fd_in_nested), rig.ctl.guest_fd.0 as i32);
    assert_eq!(i32_at(&nested_out, 0), 7, "driver output reaches the guest");

    // A Simple control passes through with its nested params.
    let arch = rig
        .proxy
        .driver_abi()
        .unwrap()
        .rm_control(c::NV2080_CTRL_CMD_MC_GET_ARCH_INFO)
        .unwrap()
        .max_payload as usize;
    rig.put(
        A,
        &ctl54(c::NV2080_CTRL_CMD_MC_GET_ARCH_INFO, arch).to_bytes(),
    );
    rig.ioctl(&rig.ctl, req, 32).unwrap();
    assert_eq!(i32_at(&rig.get(B, 4), 0), 7);
    assert_eq!(u64_at(&rig.get(A, 32), params_off), B);
    assert!(!leaks_broker_values(&rig.get(A, 32), &[]));

    let before = rig.dispatched();
    for (cmd, size, nested_fd) in [
        // Topology leaks: refused with a status, as gVisor refuses a control.
        (c::NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS, 4, 0),
        // Wrong paramsSize, unknown fd, wrong fd class.
        (
            c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD,
            20,
            rig.ctl.guest_fd.0 as i32,
        ),
        (c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD, 24, 4242),
        (
            c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD,
            24,
            rig.uvm.guest_fd.0 as i32,
        ),
    ] {
        let mut nested = vec![0u8; 24];
        put_i32(&mut nested, fd_in_nested, nested_fd);
        rig.put(B, &nested);
        rig.put(A, &ctl54(cmd, size).to_bytes());
        let ret = rig.ioctl(&rig.ctl, req, 32);
        let status = Nvos54Parameters::from_bytes(&rig.get(A, 32))
            .unwrap()
            .status;
        assert!(
            ret.is_err() || (ret == Ok(0) && status == c::NV_ERR_NOT_SUPPORTED),
            "cmd 0x{cmd:x}: {ret:?} status 0x{status:x}"
        );
    }
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn rm_alloc_os_event_translates_nested_event_fd_and_other_real_classes_fail_closed() {
    let rig = Rig::new();
    let data_off = offset_of!(Nv0005AllocParameters, data);
    let event_fd = rig.proxy.open_ctl(2).unwrap();
    let nested = Nv0005AllocParameters {
        h_parent_client: NvHandle(CLIENT),
        data: NvP64(u64::from(event_fd.guest_fd.0)),
        ..Default::default()
    };
    for (i, os64) in [false, true].into_iter().enumerate() {
        let new = 0x90 + i as u32;
        let primary = if os64 {
            Nvos64Parameters {
                h_root: NvHandle(CLIENT),
                h_object_parent: NvHandle(DEVICE),
                h_object_new: NvHandle(new),
                h_class: c::NV01_EVENT_OS_EVENT.raw(),
                p_alloc_parms: NvP64(B),
                ..Default::default()
            }
            .to_bytes()
        } else {
            Nvos21Parameters {
                h_root: NvHandle(CLIENT),
                h_object_parent: NvHandle(DEVICE),
                h_object_new: NvHandle(new),
                h_class: c::NV01_EVENT_OS_EVENT.raw(),
                p_alloc_parms: NvP64(B),
                ..Default::default()
            }
            .to_bytes()
        };
        rig.put(A, &primary);
        rig.put(B, &nested.to_bytes());
        let len = primary.len();
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, len), len)
            .unwrap();
        let seen = rig.last_seen().2;
        let nested_at = len.next_multiple_of(64);
        assert_eq!(u64_at(&seen, 16), ARENA_BASE + nested_at as u64);
        assert_eq!(
            u64_at(&seen, nested_at + data_off),
            u64::from(event_fd.broker_fd.0)
        );
        assert_eq!(u64_at(&rig.get(A, len), 16), B);
        assert_eq!(
            u64_at(&rig.get(B, 24), data_off),
            u64::from(event_fd.guest_fd.0)
        );
        assert!(matches!(
            rig.proxy.with_object_tree(|t| t
                .get(RmClientHandle(CLIENT), RmObjectHandle(new))
                .map(|n| n.kind)),
            Some(RmObjectKind::EventOsDescriptor { broker_fd }) if broker_fd == event_fd.broker_fd
        ));
    }

    let before = rig.dispatched();
    // pRightsRequested, a non-frontend event fd, and real-layout classes without a
    // ported handler (here NV_MEMORY_MULTICAST_FABRIC over NVOS64) never reach the driver.
    let rights = Nvos64Parameters {
        h_root: NvHandle(CLIENT),
        h_object_parent: NvHandle(DEVICE),
        h_object_new: NvHandle(0x99),
        h_class: c::NV01_EVENT_OS_EVENT.raw(),
        p_alloc_parms: NvP64(B),
        p_rights_requested: NvP64(B + 64),
        ..Default::default()
    };
    rig.put(A, &rights.to_bytes());
    assert!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, 48), 48)
            .is_err()
    );
    let bad_fd = Nv0005AllocParameters {
        data: NvP64(u64::from(rig.uvm.guest_fd.0)),
        ..nested
    };
    rig.put(B, &bad_fd.to_bytes());
    let plain = Nvos64Parameters {
        p_rights_requested: NvP64(0),
        ..rights
    };
    rig.put(A, &plain.to_bytes());
    assert!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, 48), 48)
            .is_err()
    );
    let unported = Nvos64Parameters {
        h_class: c::NV_MEMORY_MULTICAST_FABRIC.raw(),
        ..plain
    };
    rig.put(A, &unported.to_bytes());
    assert_eq!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, 48), 48),
        Ok(0)
    );
    let out = Nvos64Parameters::from_bytes(&rig.get(A, 48)).unwrap();
    assert_eq!(out.status, c::NV_ERR_INVALID_CLASS);
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn vid_heap_alloc_size_stages_nested_address_and_tracks_memory() {
    let rig = Rig::new();
    let addr_off = c::NVOS32_ALLOC_SIZE_ADDRESS_OFFSET as usize;
    let size_off = c::NVOS32_ALLOC_SIZE_SIZE_OFFSET as usize;
    let hmem_off = c::NVOS32_ALLOC_SIZE_HMEMORY_OFFSET as usize;
    rig.respond(move |_, buf| {
        let ptr = u64_at(buf, addr_off);
        let nested = (ptr - ARENA_BASE) as usize;
        buf[nested..nested + 8].copy_from_slice(&0xABCD_0000u64.to_le_bytes());
        buf[hmem_off..hmem_off + 4].copy_from_slice(&0x66u32.to_le_bytes());
        0
    });
    let mut p = Nvos32Parameters {
        h_root: NvHandle(CLIENT),
        h_object_parent: NvHandle(DEVICE),
        function: c::NVOS32_FUNCTION_ALLOC_SIZE,
        ..Default::default()
    }
    .to_bytes();
    p[size_off..size_off + 8].copy_from_slice(&0x20_0000u64.to_le_bytes());
    p[addr_off..addr_off + 8].copy_from_slice(&B.to_le_bytes());
    rig.put(A, &p);
    rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_VID_HEAP_CONTROL, 184), 184)
        .unwrap();
    let seen = rig.last_seen().2;
    assert_eq!(u64_at(&seen, addr_off), ARENA_BASE + 192);
    assert_eq!(u64_at(&rig.get(A, 184), addr_off), B);
    assert_eq!(u64_at(&rig.get(B, 8), 0), 0xABCD_0000);
    assert_eq!(
        rig.proxy.with_object_tree(|t| t
            .get(RmClientHandle(CLIENT), RmObjectHandle(0x66))
            .map(|n| n.kind)),
        Some(RmObjectKind::DeviceMemory { bytes: 0x20_0000 })
    );
    // Other functions (e.g. OS descriptors) fail closed.
    let mut os_desc = p.clone();
    os_desc[8..12].copy_from_slice(&c::NVOS32_FUNCTION_ALLOC_OS_DESCRIPTOR.to_le_bytes());
    rig.put(A, &os_desc);
    assert!(
        rig.ioctl(&rig.ctl, u64::from(c::NV_ESC_RM_VID_HEAP_CONTROL), 184)
            .is_err()
    );
}

#[test]
fn ioctl_xfer_unwraps_inner_ioctl_and_rejects_nesting_and_oversize() {
    let rig = Rig::new();
    rig.put(
        B,
        &NvIoctlRegisterFd {
            ctl_fd: rig.ctl.guest_fd.0 as i32,
        }
        .to_bytes(),
    );
    let xfer = |cmd: u32, size: u32| NvIoctlXfer {
        cmd,
        size,
        ptr: NvP64(B),
    };
    rig.put(A, &xfer(c::NV_ESC_REGISTER_FD, 4).to_bytes());
    rig.ioctl(&rig.gpu, nv_iowr(c::NV_ESC_IOCTL_XFER_CMD, 16), 16)
        .unwrap();
    let (_, seen_req, seen) = rig.last_seen();
    assert_eq!(seen_req, nv_iowr(c::NV_ESC_REGISTER_FD, 4));
    assert_eq!(i32_at(&seen, 0), rig.broker_fd_of(&rig.ctl));

    let before = rig.dispatched();
    for x in [
        xfer(c::NV_ESC_IOCTL_XFER_CMD, 16),
        xfer(0x100, 4),
        xfer(c::NV_ESC_REGISTER_FD, 1 << 14),
        xfer(c::NV_ESC_REGISTER_FD, 8),
    ] {
        rig.put(A, &x.to_bytes());
        assert!(
            rig.ioctl(&rig.gpu, u64::from(c::NV_ESC_IOCTL_XFER_CMD), 16)
                .is_err()
        );
    }
    rig.put(A, &xfer(c::NV_ESC_REGISTER_FD, 4).to_bytes());
    assert!(
        rig.ioctl(&rig.gpu, u64::from(c::NV_ESC_IOCTL_XFER_CMD), 24)
            .is_err()
    );
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn uvm_register_family_translates_rm_ctrl_fd_and_uuid_and_restores_guest_bytes() {
    let rig = Rig::new();
    let ctl_broker = rig.broker_fd_of(&rig.ctl);
    let reg = UvmRegisterGpuParams {
        gpu_uuid: NvUuid { uuid: MIG_UUID },
        rm_ctrl_fd: rig.ctl.guest_fd.0 as i32,
        h_client: NvHandle(CLIENT),
        ..Default::default()
    }
    .to_bytes();
    let vaspace = UvmRegisterGpuVaspaceParams {
        gpu_uuid: NvUuid { uuid: MIG_UUID },
        rm_ctrl_fd: rig.ctl.guest_fd.0 as i32,
        h_client: NvHandle(CLIENT),
        ..Default::default()
    }
    .to_bytes();
    let channel = UvmRegisterChannelParams {
        gpu_uuid: NvUuid { uuid: MIG_UUID },
        rm_ctrl_fd: rig.ctl.guest_fd.0 as i32,
        h_client: NvHandle(CLIENT),
        ..Default::default()
    }
    .to_bytes();
    let mut map = UvmMapExternalAllocationParams {
        gpu_attributes_count: 1,
        rm_ctrl_fd: rig.ctl.guest_fd.0 as i32,
        h_client: CLIENT,
        ..Default::default()
    };
    map.per_gpu_attributes[0].gpu_uuid = NvUuid { uuid: MIG_UUID };
    let map = map.to_bytes();

    // Forwarded as gVisor forwards them: the VAs are the guest's, in the UVM VA space.
    let before = rig.dispatched();
    for (cmd, bytes) in [
        (c::UVM_REGISTER_CHANNEL, channel),
        (c::UVM_MAP_EXTERNAL_ALLOCATION, map),
    ] {
        rig.put(A, &bytes);
        assert_eq!(rig.ioctl(&rig.uvm, u64::from(cmd), bytes.len()), Ok(0));
    }
    assert_eq!(rig.dispatched(), before + 2);

    for (cmd, bytes, fd_off) in [
        (
            c::UVM_REGISTER_GPU,
            reg,
            offset_of!(UvmRegisterGpuParams, rm_ctrl_fd),
        ),
        (
            c::UVM_REGISTER_GPU_VASPACE,
            vaspace,
            offset_of!(UvmRegisterGpuVaspaceParams, rm_ctrl_fd),
        ),
    ] {
        let len = bytes.len();
        // A driver that echoes the host UUID into its output.
        rig.respond(|_, buf| {
            buf[..16].copy_from_slice(&HOST_UUID);
            0
        });
        rig.put(A, &bytes);
        rig.ioctl(&rig.uvm, u64::from(cmd), len).unwrap();
        let seen = rig.last_seen().2;
        assert_eq!(i32_at(&seen, fd_off), ctl_broker, "cmd 0x{cmd:x}");
        assert_eq!(&seen[..16], &HOST_UUID, "driver gets the host UUID");
        let out = rig.get(A, len);
        assert_eq!(i32_at(&out, fd_off), rig.ctl.guest_fd.0 as i32);
        assert!(
            !out.windows(16).any(|w| w == HOST_UUID),
            "cmd 0x{cmd:x} leaks host UUID"
        );
        assert!(!leaks_broker_values(&out, &[ctl_broker]));

        // Negative rmCtrlFd passes through untouched; other bad fds and sizes fail closed.
        let mut neg = bytes.clone();
        put_i32(&mut neg, fd_off, -1);
        rig.put(A, &neg);
        rig.ioctl(&rig.uvm, u64::from(cmd), len).unwrap();
        assert_eq!(i32_at(&rig.last_seen().2, fd_off), -1);
        let before = rig.dispatched();
        for bad in [rig.uvm.guest_fd.0 as i32, 4242] {
            let mut b = bytes.clone();
            put_i32(&mut b, fd_off, bad);
            rig.put(A, &b);
            assert!(rig.ioctl(&rig.uvm, u64::from(cmd), len).is_err());
        }
        let mut host = bytes.clone();
        host[..16].copy_from_slice(&HOST_UUID);
        rig.put(A, &host);
        assert!(matches!(
            rig.ioctl(&rig.uvm, u64::from(cmd), len),
            Err(PassthroughError::DeviceNotAssigned(_))
        ));
        rig.put(A, &bytes);
        assert!(rig.ioctl(&rig.uvm, u64::from(cmd), len - 4).is_err());
        assert_eq!(rig.dispatched(), before);
    }
}

#[test]
fn uvm_mm_initialize_translates_uvm_fd_and_hides_forced_sharing_mode() {
    let rig = Rig::new();
    let init = UvmInitializeParams {
        flags: 0,
        rm_status: 0,
        reserved: 0,
    };
    rig.put(A, &init.encode());
    rig.ioctl(&rig.uvm, UVM_INITIALIZE, UvmInitializeParams::WIRE_LEN)
        .unwrap();
    let forced = u64_at(&rig.last_seen().2, 0);
    assert_ne!(forced & UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE, 0);
    let guest_flags = u64_at(&rig.get(A, 16), 0);
    assert_eq!(guest_flags & UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE, 0);

    let mm = rig.proxy.open_uvm(2).unwrap();
    let status_off = offset_of!(UvmMmInitializeParams, rm_status);
    rig.respond(move |_, buf| {
        put_i32(buf, status_off, c::NV_WARN_NOTHING_TO_DO as i32);
        0
    });
    let p = UvmMmInitializeParams {
        uvm_fd: rig.uvm.guest_fd.0 as i32,
        rm_status: 0,
    };
    rig.put(A, &p.to_bytes());
    rig.ioctl(&mm, u64::from(c::UVM_MM_INITIALIZE), 8).unwrap();
    assert_eq!(i32_at(&rig.last_seen().2, 0), rig.broker_fd_of(&rig.uvm));
    let out = rig.get(A, 8);
    assert_eq!(i32_at(&out, 0), rig.uvm.guest_fd.0 as i32);
    assert_eq!(i32_at(&out, status_off), 0, "NOTHING_TO_DO becomes NV_OK");

    // A uvm fd whose sharing mode the guest asked for keeps the host status.
    let own = rig.proxy.open_uvm(2).unwrap();
    rig.respond(|_, _| 0);
    let asked = UvmInitializeParams {
        flags: UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE,
        ..init
    };
    rig.put(A, &asked.encode());
    rig.proxy
        .ioctl(
            IoctlCaller::Guest,
            own.guest_fd,
            UVM_INITIALIZE,
            A,
            16,
            &rig.mem,
        )
        .unwrap();
    rig.respond(move |_, buf| {
        put_i32(buf, status_off, c::NV_WARN_NOTHING_TO_DO as i32);
        0
    });
    rig.put(
        A,
        &UvmMmInitializeParams {
            uvm_fd: own.guest_fd.0 as i32,
            rm_status: 0,
        }
        .to_bytes(),
    );
    rig.ioctl(&mm, u64::from(c::UVM_MM_INITIALIZE), 8).unwrap();
    assert_eq!(
        i32_at(&rig.get(A, 8), status_off),
        c::NV_WARN_NOTHING_TO_DO as i32
    );

    for bad in [rig.ctl.guest_fd.0 as i32, 4242, -1] {
        rig.put(
            A,
            &UvmMmInitializeParams {
                uvm_fd: bad,
                rm_status: 0,
            }
            .to_bytes(),
        );
        assert!(rig.ioctl(&mm, u64::from(c::UVM_MM_INITIALIZE), 8).is_err());
    }
    assert!(rig.ioctl(&mm, u64::from(c::UVM_MM_INITIALIZE), 4).is_err());
}

#[test]
fn hostile_guest_rewriting_embedded_fds_and_pointers_mid_call_never_reaches_driver() {
    let rig = Arc::new(Rig::new());
    let ctl_guest = rig.ctl.guest_fd.0 as i32;
    let ctl_broker = rig.broker_fd_of(&rig.ctl);
    let fd_in_nested = offset_of!(Nv0000CtrlOsUnixExportObjectToFdParams, fd);
    let req = nv_iowr(c::NV_ESC_RM_CONTROL, 32);
    let primary = Nvos54Parameters {
        h_client: NvHandle(CLIENT),
        h_object: NvHandle(CLIENT),
        cmd: c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECT_TO_FD,
        flags: 0,
        params: NvP64(B),
        params_size: 24,
        status: 0,
    };
    rig.put(A, &primary.to_bytes());
    rig.put(
        B,
        &Nv0000CtrlOsUnixExportObjectToFdParams {
            fd: ctl_guest,
            ..Default::default()
        }
        .to_bytes(),
    );

    let stop = Arc::new(AtomicBool::new(false));
    let mutator = {
        let (rig, stop) = (Arc::clone(&rig), Arc::clone(&stop));
        let uvm_guest = rig.uvm.guest_fd.0 as i32;
        thread::spawn(move || {
            let mut flip = false;
            while !stop.load(Ordering::Relaxed) {
                flip = !flip;
                let fd = if flip { uvm_guest } else { ctl_guest };
                rig.put(B + fd_in_nested as u64, &fd.to_le_bytes());
                let ptr = if flip { B + 0x100 } else { B };
                rig.put(A + 16, &ptr.to_le_bytes());
            }
        })
    };
    let mut ok = 0;
    for _ in 0..2000 {
        if rig.ioctl(&rig.ctl, req, 32).is_ok() {
            ok += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    mutator.join().unwrap();

    let seen = rig.driver().seen.lock().unwrap().clone();
    assert!(ok > 0, "no ioctl got through the mutator");
    assert_eq!(seen.len(), ok);
    for (_, _, bytes) in &seen {
        assert_eq!(u64_at(bytes, 16), ARENA_BASE + 64);
        assert_eq!(i32_at(bytes, 64 + fd_in_nested), ctl_broker);
    }
}

#[test]
fn staged_path_requires_an_abi_wired_proxy() {
    let proxy = NvidiaProxy::new(
        FakeDriver::new(),
        Vec::new(),
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = proxy.open_ctl(2).unwrap();
    let mem = AtomicGuestMemory::new(MEM_BASE, 0x1000);
    mem.write_bytes(MEM_BASE, &(ctl.guest_fd.0 as i32).to_le_bytes())
        .unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            nv_iowr(c::NV_ESC_REGISTER_FD, 4),
            MEM_BASE,
            4,
            &mem
        ),
        Err(PassthroughError::IoctlDenied { .. })
    ));
    assert_eq!(proxy.passthrough().dispatched_ioctl_count(), 0);
}

#[test]
fn ioc_size_must_equal_param_len_so_real_blocks_never_take_the_flat_path() {
    let rig = Rig::new();
    // Review repro: a real NVOS21 for a compute class whose `pAllocParms` is a raw guest
    // pointer, sent as `_IOWR(.., 32)` with a 40-byte (flat-layout) length.
    let alloc = Nvos21Parameters {
        h_root: NvHandle(CLIENT),
        h_object_parent: NvHandle(DEVICE),
        h_object_new: NvHandle(0xA0),
        h_class: 0xC7C0,
        p_alloc_parms: NvP64(0x7fff_dead_b000),
        ..Default::default()
    };
    let mut block = alloc.to_bytes();
    block.resize(40, 0);
    rig.put(A, &block);
    let before = rig.dispatched();
    for (r, len) in [
        (nv_iowr(c::NV_ESC_RM_ALLOC, 32), 40),
        (nv_iowr(c::NV_ESC_RM_ALLOC, 48), 40),
        (nv_iowr(c::NV_ESC_RM_ALLOC, 40), 32),
    ] {
        assert!(matches!(
            rig.ioctl(&rig.ctl, r, len),
            Err(PassthroughError::ValidationFailed(_))
        ));
    }

    // RM_CONTROL: a real NVOS54 header followed by flat-looking payload bytes.
    let mut ctl = Nvos54Parameters {
        h_client: NvHandle(CLIENT),
        h_object: NvHandle(CLIENT),
        cmd: c::NV2080_CTRL_CMD_MC_GET_ARCH_INFO,
        flags: 0,
        params: NvP64(0x7fff_dead_b000),
        params_size: 8,
        status: 0,
    }
    .to_bytes();
    ctl.resize(56, 0);
    rig.put(A, &ctl);
    for (r, len) in [
        (nv_iowr(c::NV_ESC_RM_CONTROL, 32), 56),
        (nv_iowr(c::NV_ESC_RM_CONTROL, 56), 32),
    ] {
        assert!(matches!(
            rig.ioctl(&rig.ctl, r, len),
            Err(PassthroughError::ValidationFailed(_))
        ));
    }
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn vid_heap_alloc_size_prechecks_parent_and_handle_before_dispatch() {
    let rig = Rig::new();
    let hmem_off = c::NVOS32_ALLOC_SIZE_HMEMORY_OFFSET as usize;
    let alloc = |parent: u32, h_memory: u32| {
        let mut p = Nvos32Parameters {
            h_root: NvHandle(CLIENT),
            h_object_parent: NvHandle(parent),
            function: c::NVOS32_FUNCTION_ALLOC_SIZE,
            ..Default::default()
        }
        .to_bytes();
        p[hmem_off..hmem_off + 4].copy_from_slice(&h_memory.to_le_bytes());
        p
    };
    let req = nv_iowr(c::NV_ESC_RM_VID_HEAP_CONTROL, 184);
    let before = rig.dispatched();
    // Unknown parent, and a handle that already exists.
    for p in [alloc(0x4444, 0), alloc(DEVICE, DEVICE)] {
        rig.put(A, &p);
        assert!(rig.ioctl(&rig.ctl, req, 184).is_err());
    }
    assert_eq!(rig.dispatched(), before);
    rig.put(A, &alloc(DEVICE, 0x67));
    rig.ioctl(&rig.ctl, req, 184).unwrap();
    assert_eq!(rig.dispatched(), before + 1);
}

#[test]
fn real_layout_rm_control_denies_host_instance_uuid_controls() {
    let rig = Rig::new();
    let abi = rig.proxy.driver_abi().unwrap();
    let before = rig.dispatched();
    for cmd in [c::NVC637_CTRL_CMD_GET_UUID, c::NVC638_CTRL_CMD_GET_UUID] {
        let size = abi.rm_control(cmd).unwrap().max_payload;
        let p = Nvos54Parameters {
            h_client: NvHandle(CLIENT),
            h_object: NvHandle(CLIENT),
            cmd,
            flags: 0,
            params: NvP64(B),
            params_size: size,
            status: 0,
        };
        rig.put(A, &p.to_bytes());
        assert_eq!(
            rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_CONTROL, 32), 32),
            Ok(0)
        );
        let out = Nvos54Parameters::from_bytes(&rig.get(A, 32)).unwrap();
        assert_eq!(out.status, c::NV_ERR_NOT_SUPPORTED);
    }
    assert_eq!(rig.dispatched(), before);
    assert!(
        rig.proxy
            .denied_calls()
            .contains(&(DeniedCall::Control(c::NVC638_CTRL_CMD_GET_UUID), 1))
    );
}

#[test]
fn card_info_real_layout_lists_only_assigned_gpus_renumbered() {
    let rig = Rig::new();
    let len = 32 * NvIoctlCardInfo::SIZE;
    let req = nv_iowr(c::NV_ESC_CARD_INFO, len);
    let host_card = |minor: u32| NvIoctlCardInfo {
        valid: 1,
        pci_info: NvPciInfo {
            bus: 0x10 + minor as u8,
            vendor_id: 0x10DE,
            device_id: 0x2330,
            ..Default::default()
        },
        gpu_id: minor << 8,
        interrupt_line: 16,
        reg_address: 0xF000_0000 + (u64::from(minor) << 24),
        reg_size: 16 << 20,
        minor_number: minor,
        dev_name: *b"host-gpu-n",
        ..Default::default()
    };
    // The rig's GPU is host minor 3; the driver also lists two that are not assigned.
    let listed = |minors: &'static [u32]| {
        move |_: u64, buf: &mut [u8]| {
            buf.fill(0);
            for (slot, &minor) in minors.iter().enumerate() {
                let entry = &mut buf[slot * NvIoctlCardInfo::SIZE..];
                host_card(minor).write_bytes(entry).unwrap();
            }
            0
        }
    };
    let call = || {
        rig.put(A, &vec![0xAB; len]);
        let ret = rig.ioctl(&rig.ctl, req, len);
        (ret, rig.get(A, len))
    };

    rig.respond(listed(&[0, 3, 5]));
    let (ret, out) = call();
    assert_eq!(ret, Ok(0));
    let visible = NvIoctlCardInfo {
        gpu_id: rig.proxy.assigned_gpus()[0].virtual_gpu_id,
        minor_number: 0,
        interrupt_line: 0,
        dev_name: [0; 10],
        ..host_card(3)
    };
    let (first, rest) = out.split_at(NvIoctlCardInfo::SIZE);
    assert_eq!(first, visible.to_bytes());
    assert!(rest.iter().all(|&b| b == 0), "unassigned cards leak");

    // A card the driver does not list is not invented; a failed call copies nothing out.
    rig.respond(listed(&[0, 5]));
    assert!(call().1.iter().all(|&b| b == 0));
    rig.respond(|_, _| -5);
    assert_eq!(call(), (Ok(-5), vec![0xAB; len]));

    // Any other length, the legacy flat 1024 B table included, is refused before the driver.
    let before = rig.dispatched();
    let raw = u64::from(c::NV_ESC_CARD_INFO);
    for (r, n) in [
        (nv_iowr(c::NV_ESC_CARD_INFO, 1024), 1024),
        (nv_iowr(c::NV_ESC_CARD_INFO, len - 8), len - 8),
        (nv_iowr(c::NV_ESC_CARD_INFO, len + 72), len + 72),
        (raw, 1024),
    ] {
        rig.put(A, &vec![0xAB; n]);
        assert!(matches!(
            rig.ioctl(&rig.ctl, r, n),
            Err(PassthroughError::ValidationFailed(_) | PassthroughError::ParamTooLarge { .. })
        ));
        assert_eq!(rig.get(A, n), vec![0xAB; n]);
    }
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn card_info_real_layout_lists_only_assigned_gpus_renumbered() {
    let rig = Rig::new();
    let len = 32 * NvIoctlCardInfo::SIZE;
    let req = nv_iowr(c::NV_ESC_CARD_INFO, len);
    let host_card = |minor: u32| NvIoctlCardInfo {
        valid: 1,
        pci_info: NvPciInfo {
            bus: 0x10 + minor as u8,
            vendor_id: 0x10DE,
            device_id: 0x2330,
            ..Default::default()
        },
        gpu_id: minor << 8,
        interrupt_line: 16,
        reg_address: 0xF000_0000 + (u64::from(minor) << 24),
        reg_size: 16 << 20,
        minor_number: minor,
        dev_name: *b"host-gpu-n",
        ..Default::default()
    };
    // The rig's GPU is host minor 3; the driver also lists two that are not assigned.
    let listed = |minors: &'static [u32]| {
        move |_: u64, buf: &mut [u8]| {
            buf.fill(0);
            for (slot, &minor) in minors.iter().enumerate() {
                let entry = &mut buf[slot * NvIoctlCardInfo::SIZE..];
                host_card(minor).write_bytes(entry).unwrap();
            }
            0
        }
    };
    let call = || {
        rig.put(A, &vec![0xAB; len]);
        let ret = rig.ioctl(&rig.ctl, req, len);
        (ret, rig.get(A, len))
    };

    rig.respond(listed(&[0, 3, 5]));
    let (ret, out) = call();
    assert_eq!(ret, Ok(0));
    let visible = NvIoctlCardInfo {
        gpu_id: rig.proxy.assigned_gpus()[0].virtual_gpu_id,
        minor_number: 0,
        interrupt_line: 0,
        dev_name: [0; 10],
        ..host_card(3)
    };
    let (first, rest) = out.split_at(NvIoctlCardInfo::SIZE);
    assert_eq!(first, visible.to_bytes());
    assert!(rest.iter().all(|&b| b == 0), "unassigned cards leak");

    // A card the driver does not list is not invented; a failed call copies nothing out.
    rig.respond(listed(&[0, 5]));
    assert!(call().1.iter().all(|&b| b == 0));
    rig.respond(|_, _| -5);
    assert_eq!(call(), (Ok(-5), vec![0xAB; len]));

    // Any other length, the legacy flat 1024 B table included, is refused before the driver.
    let before = rig.dispatched();
    let raw = u64::from(c::NV_ESC_CARD_INFO);
    for (r, n) in [
        (nv_iowr(c::NV_ESC_CARD_INFO, 1024), 1024),
        (nv_iowr(c::NV_ESC_CARD_INFO, len - 8), len - 8),
        (nv_iowr(c::NV_ESC_CARD_INFO, len + 72), len + 72),
        (raw, 1024),
    ] {
        rig.put(A, &vec![0xAB; n]);
        assert!(matches!(
            rig.ioctl(&rig.ctl, r, n),
            Err(PassthroughError::ValidationFailed(_) | PassthroughError::ParamTooLarge { .. })
        ));
        assert_eq!(rig.get(A, n), vec![0xAB; n]);
    }
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn card_info_real_layout_lists_only_assigned_gpus_renumbered() {
    let rig = Rig::new();
    let len = 32 * NvIoctlCardInfo::SIZE;
    let req = nv_iowr(c::NV_ESC_CARD_INFO, len);
    let host_card = |minor: u32| NvIoctlCardInfo {
        valid: 1,
        pci_info: NvPciInfo {
            bus: 0x10 + minor as u8,
            vendor_id: 0x10DE,
            device_id: 0x2330,
            ..Default::default()
        },
        gpu_id: minor << 8,
        interrupt_line: 16,
        reg_address: 0xF000_0000 + (u64::from(minor) << 24),
        reg_size: 16 << 20,
        minor_number: minor,
        dev_name: *b"host-gpu-n",
        ..Default::default()
    };
    // The rig's GPU is host minor 3; the driver also lists two that are not assigned.
    let listed = |minors: &'static [u32]| {
        move |_: u64, buf: &mut [u8]| {
            buf.fill(0);
            for (slot, &minor) in minors.iter().enumerate() {
                let entry = &mut buf[slot * NvIoctlCardInfo::SIZE..];
                host_card(minor).write_bytes(entry).unwrap();
            }
            0
        }
    };
    let call = || {
        rig.put(A, &vec![0xAB; len]);
        let ret = rig.ioctl(&rig.ctl, req, len);
        (ret, rig.get(A, len))
    };

    rig.respond(listed(&[0, 3, 5]));
    let (ret, out) = call();
    assert_eq!(ret, Ok(0));
    let visible = NvIoctlCardInfo {
        gpu_id: rig.proxy.assigned_gpus()[0].virtual_gpu_id,
        minor_number: 0,
        interrupt_line: 0,
        dev_name: [0; 10],
        ..host_card(3)
    };
    let (first, rest) = out.split_at(NvIoctlCardInfo::SIZE);
    assert_eq!(first, visible.to_bytes());
    assert!(rest.iter().all(|&b| b == 0), "unassigned cards leak");

    // A card the driver does not list is not invented; a failed call copies nothing out.
    rig.respond(listed(&[0, 5]));
    assert!(call().1.iter().all(|&b| b == 0));
    rig.respond(|_, _| -5);
    assert_eq!(call(), (Ok(-5), vec![0xAB; len]));

    // Any other length, the legacy flat 1024 B table included, is refused before the driver.
    let before = rig.dispatched();
    let raw = u64::from(c::NV_ESC_CARD_INFO);
    for (r, n) in [
        (nv_iowr(c::NV_ESC_CARD_INFO, 1024), 1024),
        (nv_iowr(c::NV_ESC_CARD_INFO, len - 8), len - 8),
        (nv_iowr(c::NV_ESC_CARD_INFO, len + 72), len + 72),
        (raw, 1024),
    ] {
        rig.put(A, &vec![0xAB; n]);
        assert!(matches!(
            rig.ioctl(&rig.ctl, r, n),
            Err(PassthroughError::ValidationFailed(_) | PassthroughError::ParamTooLarge { .. })
        ));
        assert_eq!(rig.get(A, n), vec![0xAB; n]);
    }
    assert_eq!(rig.dispatched(), before);
}
