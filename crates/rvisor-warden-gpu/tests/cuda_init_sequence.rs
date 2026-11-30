#![forbid(unsafe_code)]

//! The device calls of a CUDA process up to its first compute object, run end to end
//! through `NvidiaProxy` against the driver stand-in.
//!
//! The order is the native trace of a plain CUDA program (CUDA 13.0 runtime, libcuda
//! 580.95.05) recorded on an RTX 5090 by the gpu swath's tracer: its 155 calls with
//! immediate repeats folded, without the 40 NV2080 info controls, the mmaps, and the
//! re-opens of the same nodes. Every call must succeed, except `NV_ESC_NUMA_INFO`, which
//! is refused as gVisor refuses it.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::mem::offset_of;
use std::sync::atomic::Ordering;

use real_rm::{A, ASSIGNED, B, Rig, nv_iowr};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuGetIdInfoV2Params, Nv0000CtrlGpuGetPciInfoParams, Nv0080AllocParameters,
    NvIoctlCardInfo, NvIoctlNvos33ParametersWithFd, NvIoctlRegisterFd, NvIoctlSysParams,
    Nvos33Parameters, UvmGpuMappingAttributes, UvmMapExternalAllocationParams,
    UvmMmInitializeParams, UvmRegisterGpuParams, UvmRegisterGpuVaspaceParams,
};
use rvisor_warden_gpu::abi::{ClassId, NvHandle};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::{PassthroughError, PassthroughFd};

const DEVICE: u32 = 0xD000;
const SUBDEVICE: u32 = 0xD001;
const VASPACE: u32 = 0xD010;
const GROUP: u32 = 0xD020;
const CHANNEL: u32 = 0xD030;

struct Script {
    rig: Rig,
}

impl Script {
    fn frontend(&self, fd: &PassthroughFd, nr: u32, block: &[u8]) -> Vec<u8> {
        self.rig.put(A, block);
        let ret = self.rig.ioctl(fd, nv_iowr(nr, block.len()), block.len());
        assert_eq!(ret, Ok(0), "frontend 0x{nr:x}");
        self.rig.get(A, block.len())
    }

    fn uvm(&self, cmd: u32, block: &[u8]) -> Result<i32, PassthroughError> {
        self.rig.put(A, block);
        self.rig.ioctl(&self.rig.uvm, u64::from(cmd), block.len())
    }

    /// A control the trace shows answered `NV_OK`, at the active table's size.
    fn control(&self, client: u32, object: u32, cmd: u32, params: Option<&[u8]>) -> Vec<u8> {
        let abi = self.rig.proxy.driver_abi().unwrap();
        let zeros;
        let params = match params {
            Some(p) => p,
            None => {
                zeros = vec![0; abi.rm_control(cmd).map_or(0, |s| s.max_payload as usize)];
                &zeros
            }
        };
        self.rig.control(client, object, cmd, params).ok()
    }

    fn alloc(&self, client: u32, parent: u32, new: u32, class: ClassId) -> u32 {
        let abi = self.rig.proxy.driver_abi().unwrap();
        let size = abi.rm_alloc(class).unwrap().max_payload as usize;
        let params = vec![0u8; size];
        let a = self.rig.alloc(
            client,
            parent,
            new,
            class.raw(),
            (size != 0).then_some(&params[..]),
        );
        assert_eq!(
            (a.ret, a.out.status),
            (Ok(0), 0),
            "class 0x{:x}",
            class.raw()
        );
        a.out.h_object_new.0
    }
}

#[test]
fn cuda_init_reaches_its_first_compute_object() {
    let s = Script { rig: Rig::new() };
    let rig = &s.rig;
    let vid = rig.virtual_gpu_id();
    let uvm2 = rig.proxy.open_uvm(2).unwrap();

    // Probe client: system parameters, the card table, the build version, then free.
    s.frontend(&rig.ctl, c::NV_ESC_SYS_PARAMS, &[0; NvIoctlSysParams::SIZE]);
    let cards = s.frontend(
        &rig.ctl,
        c::NV_ESC_CARD_INFO,
        &[0; 32 * NvIoctlCardInfo::SIZE],
    );
    let card = NvIoctlCardInfo::from_bytes(&cards).unwrap();
    assert_eq!((card.valid, card.gpu_id), (1, vid));
    let probe = rig.client();
    s.control(
        probe,
        probe,
        c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION,
        None,
    );
    assert_eq!(rig.free(probe, probe), (Ok(0), 0));

    // The client CUDA keeps.
    let client = rig.client();
    for _ in 0..2 {
        s.control(
            client,
            client,
            c::NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY,
            None,
        );
    }
    s.alloc(client, client, 0xCC00, c::NV_CONFIDENTIAL_COMPUTE);
    s.control(client, client, c::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES, None);

    // UVM: initialize, the mm descriptor, pageable access.
    assert_eq!(s.uvm(c::UVM_INITIALIZE, &[0; 16]), Ok(0));
    let mut mm = vec![0u8; UvmMmInitializeParams::SIZE];
    mm[offset_of!(UvmMmInitializeParams, uvm_fd)..][..4]
        .copy_from_slice(&(rig.uvm.guest_fd.0 as i32).to_le_bytes());
    rig.put(A, &mm);
    assert_eq!(
        rig.ioctl(&uvm2, u64::from(c::UVM_MM_INITIALIZE), mm.len()),
        Ok(0)
    );
    assert_eq!(s.uvm(c::UVM_PAGEABLE_MEM_ACCESS, &[0; 8]), Ok(0));

    // GPU enumeration and attach.
    let probed = s.control(client, client, c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS, None);
    assert_eq!(real_rm::ids_of(&probed[..128]), [vid]);
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO,
        None,
    );
    let mut attach = vid.to_le_bytes().to_vec();
    attach.resize(132, 0xFF);
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_ATTACH_IDS,
        Some(&attach),
    );
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS,
        None,
    );
    let q = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id: vid,
        ..Default::default()
    };
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        Some(&q.to_bytes()),
    );
    let attached = s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        None,
    );
    assert_eq!(real_rm::ids_of(&attached), [vid]);

    // The GPU node: register the control fd, NUMA info (refused, as gVisor refuses it).
    let reg = NvIoctlRegisterFd {
        ctl_fd: rig.ctl.guest_fd.0 as i32,
    };
    s.frontend(&rig.gpu, c::NV_ESC_REGISTER_FD, &reg.to_bytes());
    rig.put(A, &[0; 560]);
    assert!(
        rig.ioctl(&rig.gpu, nv_iowr(c::NV_ESC_NUMA_INFO, 560), 560)
            .is_err()
    );

    // Device, subdevice, binary API.
    let dev = Nv0080AllocParameters::default().to_bytes();
    let a = rig.alloc(client, client, DEVICE, c::NV01_DEVICE_0.raw(), Some(&dev));
    assert_eq!(a.handle(), DEVICE);
    assert_eq!(*rig.driver().devices.lock().unwrap(), [ASSIGNED.instance]);
    for cmd in [
        c::NV0080_CTRL_CMD_HOST_GET_CAPS_V2,
        c::NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2,
        c::NV0080_CTRL_CMD_GPU_GET_NUM_SUBDEVICES,
    ] {
        s.control(client, DEVICE, cmd, None);
    }
    s.alloc(client, DEVICE, SUBDEVICE, c::NV20_SUBDEVICE_0);
    s.alloc(client, SUBDEVICE, 0xD002, c::NV2081_BINAPI);
    s.control(client, SUBDEVICE, c::NV2080_CTRL_CMD_GPU_GET_GID_INFO, None);
    s.control(
        client,
        DEVICE,
        c::NV0080_CTRL_CMD_GPU_GET_VIRTUALIZATION_MODE,
        None,
    );
    s.control(client, 0xD002, 0x2081_0108, Some(&[0; 992]));
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_MEMOP_ENABLE,
        None,
    );
    let q = Nv0000CtrlGpuGetPciInfoParams {
        gpu_id: vid,
        ..Default::default()
    };
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_PCI_INFO,
        Some(&q.to_bytes()),
    );

    // Usermode doorbell, mapped through a fresh GPU node; the shared-data page.
    let usermode = s.alloc(client, SUBDEVICE, 0xD003, c::HOPPER_USERMODE_A);
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_CLIENT_GET_ADDR_SPACE_TYPE,
        None,
    );
    let map_fd = rig.proxy.open_gpu(0, 2).unwrap();
    let map = NvIoctlNvos33ParametersWithFd {
        params: Nvos33Parameters {
            h_client: NvHandle(client),
            h_device: NvHandle(DEVICE),
            h_memory: NvHandle(usermode),
            length: 0x1000,
            ..Default::default()
        },
        fd: map_fd.guest_fd.0 as i32,
    };
    s.frontend(&rig.ctl, c::NV_ESC_RM_MAP_MEMORY, &map.to_bytes());
    assert_eq!(rig.proxy.mmap_length(map_fd.guest_fd), Some(0x1000));
    s.frontend(&rig.ctl, c::NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO, &[0; 40]);
    rig.proxy.close_fd(map_fd.guest_fd).unwrap();
    s.alloc(client, SUBDEVICE, 0xD004, c::RM_USER_SHARED_DATA);

    // Address spaces, the P2P matrix, UVM registration of the GPU and its VA space.
    s.alloc(client, DEVICE, VASPACE, c::FERMI_VASPACE_A);
    s.alloc(client, DEVICE, VASPACE + 1, c::FERMI_VASPACE_A);
    let mut p2p = vec![0u8; 1352];
    p2p[..8].copy_from_slice(&[1, 0, 0, 0, 1, 0, 0, 0]);
    p2p[8..12].copy_from_slice(&vid.to_le_bytes());
    p2p[40..44].copy_from_slice(&vid.to_le_bytes());
    s.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX,
        Some(&p2p),
    );
    let mut reg = vec![0u8; UvmRegisterGpuParams::SIZE];
    reg[offset_of!(UvmRegisterGpuParams, gpu_uuid)..][..16].copy_from_slice(&ASSIGNED.uuid);
    reg[offset_of!(UvmRegisterGpuParams, rm_ctrl_fd)..][..4]
        .copy_from_slice(&(rig.ctl.guest_fd.0 as i32).to_le_bytes());
    assert_eq!(s.uvm(c::UVM_REGISTER_GPU, &reg), Ok(0));
    assert_eq!(s.uvm(c::UVM_CREATE_RANGE_GROUP, &[0; 16]), Ok(0));
    s.alloc(client, DEVICE, 0xD011, c::NV50_MEMORY_VIRTUAL);
    let mut va = vec![0u8; UvmRegisterGpuVaspaceParams::SIZE];
    va[offset_of!(UvmRegisterGpuVaspaceParams, gpu_uuid)..][..16].copy_from_slice(&ASSIGNED.uuid);
    va[offset_of!(UvmRegisterGpuVaspaceParams, rm_ctrl_fd)..][..4]
        .copy_from_slice(&(rig.ctl.guest_fd.0 as i32).to_le_bytes());
    assert_eq!(s.uvm(c::UVM_REGISTER_GPU_VASPACE, &va), Ok(0));

    // Four video-memory allocations, each made visible to UVM.
    type M = UvmMapExternalAllocationParams;
    let mut ext = vec![0u8; M::SIZE];
    let uuid = offset_of!(M, per_gpu_attributes) + offset_of!(UvmGpuMappingAttributes, gpu_uuid);
    ext[uuid..uuid + 16].copy_from_slice(&ASSIGNED.uuid);
    ext[offset_of!(M, gpu_attributes_count)..][..8].copy_from_slice(&1u64.to_le_bytes());
    ext[offset_of!(M, rm_ctrl_fd)..][..4]
        .copy_from_slice(&(rig.ctl.guest_fd.0 as i32).to_le_bytes());
    for i in 0..4 {
        s.alloc(client, DEVICE, 0xD100 + i, c::NV01_MEMORY_LOCAL_USER);
        assert_eq!(s.uvm(c::UVM_CREATE_EXTERNAL_RANGE, &[0; 24]), Ok(0));
        assert_eq!(s.uvm(c::UVM_MAP_EXTERNAL_ALLOCATION, &ext), Ok(0));
    }

    // Channel group and its context share, host memory, the channel, the compute object.
    s.alloc(client, DEVICE, GROUP, c::KEPLER_CHANNEL_GROUP_A);
    s.alloc(client, GROUP, 0xD021, c::FERMI_CONTEXT_SHARE_A);
    s.alloc(client, DEVICE, 0xD200, c::NV01_MEMORY_SYSTEM);
    s.alloc(client, GROUP, CHANNEL, c::BLACKWELL_CHANNEL_GPFIFO_A);
    s.control(
        client,
        DEVICE,
        c::NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST,
        None,
    );
    s.alloc(client, CHANNEL, 0xD031, c::BLACKWELL_COMPUTE_B);

    let kind = |o: u32| {
        rig.proxy.with_object_tree(|t| {
            t.get(RmClientHandle(client), RmObjectHandle(o))
                .map(|n| n.kind)
        })
    };
    assert_eq!(
        kind(DEVICE),
        Some(RmObjectKind::Device {
            virtual_gpu_index: 0
        })
    );
    assert_eq!(kind(0xD031), Some(RmObjectKind::ComputeContext));
    assert_eq!(rig.proxy.total_device_vram_bytes(), 0);

    // Nothing but NUMA_INFO was refused and no guest address reached the driver.
    assert!(
        rig.proxy.denied_calls().is_empty(),
        "{:?}",
        rig.proxy.denied_calls()
    );
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);
    for seen in rig.driver().seen.lock().unwrap().iter() {
        assert!(
            !seen
                .block
                .windows(8)
                .any(|w| u64::from_le_bytes(w.try_into().unwrap()) == B),
            "guest pointer reached the driver in 0x{:x}",
            seen.request
        );
    }

    // Teardown frees the tree under the client.
    assert_eq!(rig.free(client, client), (Ok(0), 0));
    assert_eq!(kind(CHANNEL), None);
}
