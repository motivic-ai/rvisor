#![forbid(unsafe_code)]

//! Tests for Step 5 Part 2 real-layout RM ioctls, RM controls, and MIG partition refs:
//! - `NV_ESC_RM_GET_EVENT_DATA` (`NVOS41_PARAMETERS` + nested `NvUnixEvent`)
//! - `NV_ESC_RM_ALLOC_CONTEXT_DMA2` (`NVOS39_PARAMETERS`)
//! - `NV_ESC_RM_IDLE_CHANNELS` (`NVOS30_PARAMETERS` + optional handle arrays)
//! - `NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECTS_TO_FD` & `IMPORT_OBJECTS_FROM_FD`
//! - `NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS` (`busPeerIds` / `busEgmPeerIds`)
//! - `NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS` (filtered virtual device-instance bitmask)
//! - `NV2080_CTRL_CMD_GPU_EXEC_REG_OPS` (`PROFILING` capability)
//! - `AMPERE_SMC_PARTITION_REF`, `AMPERE_SMC_EXEC_PARTITION_REF`,
//!   `NVC637_CTRL_CMD_GET_UUID`, and `NVC638_CTRL_CMD_GET_UUID` (`MIG` capability)

#[path = "support/real_rm.rs"]
mod real_rm;

use std::collections::BTreeMap;
use std::mem::offset_of;

use real_rm::{A, ARENA_BASE, ASSIGNED, B, C, DRIVER_VERSION, HOST_GPUS, Rig, nv_iowr, u64_at};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuGetIdInfoV2Params, Nv0000CtrlOsUnixExportObjectsToFdParams,
    Nv0000CtrlOsUnixImportObjectsFromFdParams, Nv0000CtrlSystemGetP2pCapsParams,
    Nv0080AllocParameters, Nv2080AllocParameters, Nv2080CtrlGpuExecRegOpsParams,
    Nv2080CtrlGpuRegOp, NvUnixEvent, Nvc637AllocationParameters, Nvc637CtrlGetUuidParams,
    Nvc638AllocationParameters, Nvc638CtrlGetUuidParams, Nvos30Parameters, Nvos39Parameters,
    Nvos41Parameters, Nvos54Parameters, Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{NvHandle, NvP64};
use rvisor_warden_gpu::nvidia::{GpuUuid, IoctlCaller, MigSliceAssignment};
use rvisor_warden_gpu::object_tree::{NonCheckpointableReason, RmClientHandle, RmObjectHandle};
use rvisor_warden_gpu::passthrough::{
    CapabilityMask, GuestFd, GuestFdTable, PassthroughError, PassthroughFd,
};

fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

struct Table(BTreeMap<i32, GuestFd>);

impl GuestFdTable for Table {
    fn resolve(&self, raw_fd: i32) -> Option<GuestFd> {
        self.0.get(&raw_fd).copied()
    }
}

fn ioctl_fds(
    rig: &Rig,
    fd: &PassthroughFd,
    request: u64,
    len: usize,
    fds: &dyn GuestFdTable,
) -> Result<i32, PassthroughError> {
    rig.proxy.ioctl_with_fds(
        IoctlCaller::Guest,
        fd.guest_fd,
        request,
        A,
        len,
        &rig.mem,
        fds,
    )
}

fn setup_client_device_subdevice(rig: &Rig) -> (u32, u32, u32) {
    let root = rig.client();
    let info = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id: rig.virtual_gpu_id(),
        ..Default::default()
    };
    assert_eq!(
        rig.control(
            root,
            root,
            c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
            &info.to_bytes(),
        )
        .out
        .status,
        0
    );
    let dev_params = Nv0080AllocParameters {
        device_id: 0,
        ..Default::default()
    };
    assert_eq!(
        rig.alloc(
            root,
            root,
            0xD001,
            c::NV01_DEVICE_0.raw(),
            Some(&dev_params.to_bytes()),
        )
        .out
        .status,
        0
    );
    let sub_params = Nv2080AllocParameters { sub_device_id: 0 };
    assert_eq!(
        rig.alloc(
            root,
            0xD001,
            0x5D01,
            c::NV20_SUBDEVICE_0.raw(),
            Some(&sub_params.to_bytes()),
        )
        .out
        .status,
        0
    );
    (root, 0xD001, 0x5D01)
}

#[test]
fn rm_get_event_data_stages_nv_unix_event_and_restores_guest_pointer() {
    let rig = Rig::new();
    let req = nv_iowr(c::NV_ESC_RM_GET_EVENT_DATA, Nvos41Parameters::SIZE);

    rig.hook(|request, buf| {
        if ((request & 0xFF) as u32) != c::NV_ESC_RM_GET_EVENT_DATA {
            return None;
        }
        let mut p = Nvos41Parameters::from_bytes(buf).unwrap();
        let off = (p.p_event.0 - ARENA_BASE) as usize;
        assert!(off >= Nvos41Parameters::SIZE && off + NvUnixEvent::SIZE <= buf.len());
        let ev = NvUnixEvent {
            h_object: NvHandle(0xE001),
            notify_index: 7,
            info32: 0xDEAD_BEEF,
            info16: 0x42,
        };
        ev.write_bytes(&mut buf[off..]).unwrap();
        p.more_events = 1;
        p.status = 0;
        p.write_bytes(buf).unwrap();
        Some(0)
    });

    rig.put(B, &[0xAA; NvUnixEvent::SIZE]);
    let p = Nvos41Parameters {
        p_event: NvP64(B),
        more_events: 0,
        status: 0xFF,
    };
    rig.put(A, &p.to_bytes());
    let ret = rig.ioctl(&rig.ctl, req, Nvos41Parameters::SIZE).unwrap();
    assert_eq!(ret, 0);

    let out = Nvos41Parameters::from_bytes(&rig.get(A, Nvos41Parameters::SIZE)).unwrap();
    assert_eq!(out.p_event.0, B, "guest pEvent pointer must be restored");
    assert_eq!(out.more_events, 1);
    assert_eq!(out.status, 0);

    let ev = NvUnixEvent::from_bytes(&rig.get(B, NvUnixEvent::SIZE)).unwrap();
    assert_eq!(ev.h_object.0, 0xE001);
    assert_eq!(ev.notify_index, 7);
    assert_eq!(ev.info32, 0xDEAD_BEEF);
    assert_eq!(ev.info16, 0x42);

    // Non-zero RM status must NOT overwrite guest NvUnixEvent buffer.
    rig.hook(|request, buf| {
        if ((request & 0xFF) as u32) != c::NV_ESC_RM_GET_EVENT_DATA {
            return None;
        }
        let mut p = Nvos41Parameters::from_bytes(buf).unwrap();
        let off = (p.p_event.0 - ARENA_BASE) as usize;
        buf[off..off + NvUnixEvent::SIZE].fill(0x55);
        p.status = c::NV_ERR_OBJECT_NOT_FOUND;
        p.write_bytes(buf).unwrap();
        Some(0)
    });
    rig.put(B, &[0x33; NvUnixEvent::SIZE]);
    rig.put(A, &p.to_bytes());
    rig.ioctl(&rig.ctl, req, Nvos41Parameters::SIZE).unwrap();
    let out = Nvos41Parameters::from_bytes(&rig.get(A, Nvos41Parameters::SIZE)).unwrap();
    assert_eq!(out.status, c::NV_ERR_OBJECT_NOT_FOUND);
    assert_eq!(out.p_event.0, B);
    assert_eq!(rig.get(B, NvUnixEvent::SIZE), vec![0x33; NvUnixEvent::SIZE]);

    // Null pEvent must be rejected before reaching the driver.
    let before = rig.dispatched();
    let null_p = Nvos41Parameters {
        p_event: NvP64(0),
        more_events: 0,
        status: 0,
    };
    rig.put(A, &null_p.to_bytes());
    assert!(matches!(
        rig.ioctl(&rig.ctl, req, Nvos41Parameters::SIZE),
        Err(PassthroughError::ValidationFailed(_))
    ));
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn rm_alloc_context_dma2_tracks_graphics_context_and_enforces_caps_and_client() {
    let req = nv_iowr(c::NV_ESC_RM_ALLOC_CONTEXT_DMA2, Nvos39Parameters::SIZE);

    // Without GRAPHICS capability -> denied.
    let rig_no_gfx = Rig::new();
    let (root_ng, _dev_ng, sub_ng) = setup_client_device_subdevice(&rig_no_gfx);
    let p_ng = Nvos39Parameters {
        h_object_parent: NvHandle(root_ng),
        h_sub_device: NvHandle(sub_ng),
        h_object_new: NvHandle(0xCD01),
        h_class: 0x0000_0002,
        ..Default::default()
    };
    rig_no_gfx.put(A, &p_ng.to_bytes());
    assert!(matches!(
        rig_no_gfx.ioctl(&rig_no_gfx.ctl, req, Nvos39Parameters::SIZE),
        Err(PassthroughError::IoctlDenied { .. })
    ));

    // With GRAPHICS capability -> succeeds, tracks GraphicsContext, frees cleanly.
    let rig = Rig::with(
        CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::GRAPHICS),
        DRIVER_VERSION,
    );
    let (root, _dev, sub) = setup_client_device_subdevice(&rig);

    rig.hook(|request, buf| {
        if ((request & 0xFF) as u32) != c::NV_ESC_RM_ALLOC_CONTEXT_DMA2 {
            return None;
        }
        let mut q = Nvos39Parameters::from_bytes(buf).unwrap();
        q.status = 0;
        q.write_bytes(buf).unwrap();
        Some(0)
    });

    // Foreign client rejected before reaching driver.
    let before = rig.dispatched();
    let foreign = Nvos39Parameters {
        h_object_parent: NvHandle(0xDEAD_0001),
        h_sub_device: NvHandle(sub),
        h_object_new: NvHandle(0xCD01),
        ..Default::default()
    };
    rig.put(A, &foreign.to_bytes());
    assert!(matches!(
        rig.ioctl(&rig.ctl, req, Nvos39Parameters::SIZE),
        Err(PassthroughError::ValidationFailed(_))
    ));
    assert_eq!(rig.dispatched(), before);

    // Valid allocation tracks GraphicsContext (which blocks checkpoint until freed).
    let valid = Nvos39Parameters {
        h_object_parent: NvHandle(root),
        h_sub_device: NvHandle(sub),
        h_object_new: NvHandle(0xCD01),
        h_class: 0x0000_0002,
        limit: 4095,
        ..Default::default()
    };
    rig.put(A, &valid.to_bytes());
    let ret = rig.ioctl(&rig.ctl, req, Nvos39Parameters::SIZE).unwrap();
    assert_eq!(ret, 0);
    assert!(rig.proxy.with_object_tree(|t| {
        t.get(RmClientHandle(root), RmObjectHandle(0xCD01))
            .is_some()
    }));
    let blockers = rig
        .proxy
        .with_object_tree(|t| t.check_checkpointable())
        .unwrap_err();
    assert!(
        blockers
            .iter()
            .any(|b| matches!(b, NonCheckpointableReason::GraphicsContext { .. }))
    );

    // Freeing removes the context DMA2 object cleanly.
    let (free_ret, free_status) = rig.free(root, 0xCD01);
    assert_eq!(free_ret, Ok(0));
    assert_eq!(free_status, 0);
    assert!(rig.proxy.with_object_tree(|t| {
        t.get(RmClientHandle(root), RmObjectHandle(0xCD01))
            .is_none()
    }));
}

#[test]
fn rm_idle_channels_stages_arrays_and_enforces_client_ownership() {
    let rig = Rig::with(
        CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::GRAPHICS),
        DRIVER_VERSION,
    );
    let (root, dev, _sub) = setup_client_device_subdevice(&rig);
    let req = nv_iowr(c::NV_ESC_RM_IDLE_CHANNELS, Nvos30Parameters::SIZE);

    rig.hook(move |request, buf| {
        if ((request & 0xFF) as u32) != c::NV_ESC_RM_IDLE_CHANNELS {
            return None;
        }
        let mut q = Nvos30Parameters::from_bytes(buf).unwrap();
        if q.num_channels == 0 {
            assert_eq!(q.ph_clients.0, 0);
            assert_eq!(q.ph_devices.0, 0);
            assert_eq!(q.ph_channels.0, 0);
        } else {
            let n = q.num_channels as usize;
            let c_off = (q.ph_clients.0 - ARENA_BASE) as usize;
            let d_off = (q.ph_devices.0 - ARENA_BASE) as usize;
            let ch_off = (q.ph_channels.0 - ARENA_BASE) as usize;
            for i in 0..n {
                assert_eq!(u32_at(buf, c_off + 4 * i), root);
                assert_eq!(u32_at(buf, d_off + 4 * i), dev);
                assert_eq!(u32_at(buf, ch_off + 4 * i), 0x8000 + i as u32);
            }
        }
        q.status = 0;
        q.write_bytes(buf).unwrap();
        Some(0)
    });

    // 1. Single-channel idle: non-null stale pointers are zeroed before driver & restored.
    let single = Nvos30Parameters {
        h_client: NvHandle(root),
        h_device: NvHandle(dev),
        h_channel: NvHandle(0x8000),
        num_channels: 0,
        ph_clients: NvP64(0x1234),
        ph_devices: NvP64(0x5678),
        ph_channels: NvP64(0x9ABC),
        flags: 0,
        timeout: 1000,
        status: 0xFF,
    };
    rig.put(A, &single.to_bytes());
    rig.ioctl(&rig.ctl, req, Nvos30Parameters::SIZE).unwrap();
    let out = Nvos30Parameters::from_bytes(&rig.get(A, Nvos30Parameters::SIZE)).unwrap();
    assert_eq!(out.status, 0);
    assert_eq!(out.ph_clients.0, 0x1234);
    assert_eq!(out.ph_devices.0, 0x5678);
    assert_eq!(out.ph_channels.0, 0x9ABC);

    // 2. Multi-channel idle: stages all three arrays and restores pointers.
    let clients_addr = B;
    let devices_addr = B + 0x100;
    let channels_addr = B + 0x200;
    let mut c_buf = Vec::new();
    let mut d_buf = Vec::new();
    let mut ch_buf = Vec::new();
    for i in 0..2u32 {
        c_buf.extend_from_slice(&root.to_le_bytes());
        d_buf.extend_from_slice(&dev.to_le_bytes());
        ch_buf.extend_from_slice(&(0x8000 + i).to_le_bytes());
    }
    rig.put(clients_addr, &c_buf);
    rig.put(devices_addr, &d_buf);
    rig.put(channels_addr, &ch_buf);

    let multi = Nvos30Parameters {
        h_client: NvHandle(0),
        h_device: NvHandle(0),
        h_channel: NvHandle(0),
        num_channels: 2,
        ph_clients: NvP64(clients_addr),
        ph_devices: NvP64(devices_addr),
        ph_channels: NvP64(channels_addr),
        flags: 0,
        timeout: 1000,
        status: 0xFF,
    };
    rig.put(A, &multi.to_bytes());
    rig.ioctl(&rig.ctl, req, Nvos30Parameters::SIZE).unwrap();
    let out = Nvos30Parameters::from_bytes(&rig.get(A, Nvos30Parameters::SIZE)).unwrap();
    assert_eq!(out.status, 0);
    assert_eq!(out.ph_clients.0, clients_addr);
    assert_eq!(out.ph_devices.0, devices_addr);
    assert_eq!(out.ph_channels.0, channels_addr);

    // 3. Negative checks: global idle (hClient==0, num==0), foreign client in array, huge num.
    let before = rig.dispatched();
    let global = Nvos30Parameters {
        h_client: NvHandle(0),
        num_channels: 0,
        ..Default::default()
    };
    rig.put(A, &global.to_bytes());
    assert!(matches!(
        rig.ioctl(&rig.ctl, req, Nvos30Parameters::SIZE),
        Err(PassthroughError::ValidationFailed(_))
    ));

    let mut bad_clients = Vec::new();
    bad_clients.extend_from_slice(&root.to_le_bytes());
    bad_clients.extend_from_slice(&0xBAD0_0001u32.to_le_bytes());
    rig.put(clients_addr, &bad_clients);
    rig.put(A, &multi.to_bytes());
    assert!(matches!(
        rig.ioctl(&rig.ctl, req, Nvos30Parameters::SIZE),
        Err(PassthroughError::ValidationFailed(_))
    ));

    let huge = Nvos30Parameters {
        h_client: NvHandle(root),
        num_channels: 5000,
        ..Default::default()
    };
    rig.put(A, &huge.to_bytes());
    assert!(matches!(
        rig.ioctl(&rig.ctl, req, Nvos30Parameters::SIZE),
        Err(PassthroughError::ValidationFailed(_))
    ));
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn export_and_import_objects_to_from_fd_patch_frontend_fd_and_validate_counts() {
    let rig = Rig::new();
    let mut map = BTreeMap::new();
    map.insert(10, rig.ctl.guest_fd);
    map.insert(11, rig.gpu.guest_fd);
    map.insert(12, rig.uvm.guest_fd);
    let fds = Table(map);

    let (root, dev, _sub) = setup_client_device_subdevice(&rig);
    let req = nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);

    let expected_broker_fd = rig.gpu.broker_fd.0 as i32;
    rig.hook(move |request, buf| {
        if ((request & 0xFF) as u32) != c::NV_ESC_RM_CONTROL {
            return None;
        }
        let mut p = Nvos54Parameters::from_bytes(buf).unwrap();
        if p.cmd != c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECTS_TO_FD
            && p.cmd != c::NV0000_CTRL_CMD_OS_UNIX_IMPORT_OBJECTS_FROM_FD
        {
            return None;
        }
        let off = (p.params.0 - ARENA_BASE) as usize;
        let seen_fd = i32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        assert_eq!(seen_fd, expected_broker_fd);
        p.status = 0;
        p.write_bytes(buf).unwrap();
        Some(0)
    });

    // EXPORT_OBJECTS_TO_FD: patches fd 11 -> broker fd and restores guest fd 11.
    let exp = Nv0000CtrlOsUnixExportObjectsToFdParams {
        fd: 11,
        h_device: NvHandle(dev),
        max_objects: 2,
        num_objects: 2,
        ..Default::default()
    };
    rig.put(B, &exp.to_bytes());
    let ctl_exp = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(root),
        cmd: c::NV0000_CTRL_CMD_OS_UNIX_EXPORT_OBJECTS_TO_FD,
        params: NvP64(B),
        params_size: Nv0000CtrlOsUnixExportObjectsToFdParams::SIZE as u32,
        ..Default::default()
    };
    rig.put(A, &ctl_exp.to_bytes());
    ioctl_fds(&rig, &rig.ctl, req, Nvos54Parameters::SIZE, &fds).unwrap();
    let exp_out = rig.get(B, Nv0000CtrlOsUnixExportObjectsToFdParams::SIZE);
    assert_eq!(
        Nv0000CtrlOsUnixExportObjectsToFdParams::from_bytes(&exp_out)
            .unwrap()
            .fd,
        11
    );

    // IMPORT_OBJECTS_FROM_FD: patches fd 11 -> broker fd and restores guest fd 11.
    let imp = Nv0000CtrlOsUnixImportObjectsFromFdParams {
        fd: 11,
        h_parent: NvHandle(dev),
        num_objects: 2,
        ..Default::default()
    };
    rig.put(B, &imp.to_bytes());
    let ctl_imp = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(root),
        cmd: c::NV0000_CTRL_CMD_OS_UNIX_IMPORT_OBJECTS_FROM_FD,
        params: NvP64(B),
        params_size: Nv0000CtrlOsUnixImportObjectsFromFdParams::SIZE as u32,
        ..Default::default()
    };
    rig.put(A, &ctl_imp.to_bytes());
    ioctl_fds(&rig, &rig.ctl, req, Nvos54Parameters::SIZE, &fds).unwrap();
    let imp_out = rig.get(B, Nv0000CtrlOsUnixImportObjectsFromFdParams::SIZE);
    assert_eq!(
        Nv0000CtrlOsUnixImportObjectsFromFdParams::from_bytes(&imp_out)
            .unwrap()
            .fd,
        11
    );

    // Out-of-bounds num_objects or wrong FD class (UVM fd 12) rejected before driver.
    let before = rig.dispatched();
    let bad_exp = Nv0000CtrlOsUnixExportObjectsToFdParams {
        fd: 11,
        num_objects: 513,
        ..Default::default()
    };
    rig.put(B, &bad_exp.to_bytes());
    rig.put(A, &ctl_exp.to_bytes());
    assert!(matches!(
        ioctl_fds(&rig, &rig.ctl, req, Nvos54Parameters::SIZE, &fds),
        Err(PassthroughError::ValidationFailed(_))
    ));

    let bad_imp = Nv0000CtrlOsUnixImportObjectsFromFdParams {
        fd: 12, // UVM fd, not Frontend!
        num_objects: 1,
        ..Default::default()
    };
    rig.put(B, &bad_imp.to_bytes());
    rig.put(A, &ctl_imp.to_bytes());
    assert!(matches!(
        ioctl_fds(&rig, &rig.ctl, req, Nvos54Parameters::SIZE, &fds),
        Err(PassthroughError::ValidationFailed(_))
    ));

    let bad_imp_count = Nv0000CtrlOsUnixImportObjectsFromFdParams {
        fd: 11,
        num_objects: 129,
        ..Default::default()
    };
    rig.put(B, &bad_imp_count.to_bytes());
    rig.put(A, &ctl_imp.to_bytes());
    assert!(matches!(
        ioctl_fds(&rig, &rig.ctl, req, Nvos54Parameters::SIZE, &fds),
        Err(PassthroughError::ValidationFailed(_))
    ));
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn p2p_caps_and_device_ids_translate_virtual_ids_and_stage_peer_arrays() {
    let rig = Rig::new();
    let root = rig.client();
    let vgpu = rig.virtual_gpu_id();

    // Driver returns all 3 host devices (0b111) for GET_DEVICE_IDS; guest sees only bit 0.
    rig.hook(|request, buf| {
        if ((request & 0xFF) as u32) != c::NV_ESC_RM_CONTROL {
            return None;
        }
        let mut p = Nvos54Parameters::from_bytes(buf).unwrap();
        if p.cmd == c::NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS {
            let off = (p.params.0 - ARENA_BASE) as usize;
            buf[off..off + 4].copy_from_slice(&0b111u32.to_le_bytes());
            p.status = 0;
            p.write_bytes(buf).unwrap();
            return Some(0);
        }
        if p.cmd == c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS {
            let off = (p.params.0 - ARENA_BASE) as usize;
            let mut q = Nv0000CtrlSystemGetP2pCapsParams::from_bytes(&buf[off..]).unwrap();
            assert_eq!(q.gpu_count, 1);
            assert_eq!(q.gpu_ids[0], ASSIGNED.gpu_id);
            q.p2p_caps = 0x15;
            if q.bus_peer_ids.0 != 0 {
                let peer_off = (q.bus_peer_ids.0 - ARENA_BASE) as usize;
                buf[peer_off..peer_off + 4].copy_from_slice(&0x0000_0007u32.to_le_bytes());
            }
            if q.bus_egm_peer_ids.0 != 0 {
                let egm_off = (q.bus_egm_peer_ids.0 - ARENA_BASE) as usize;
                buf[egm_off..egm_off + 4].copy_from_slice(&0x0000_0009u32.to_le_bytes());
            }
            q.write_bytes(&mut buf[off..]).unwrap();
            p.status = 0;
            p.write_bytes(buf).unwrap();
            return Some(0);
        }
        None
    });

    let dev_res = rig.control(
        root,
        root,
        c::NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS,
        &0u32.to_le_bytes(),
    );
    assert_eq!(dev_res.out.status, 0);
    assert_eq!(u32_at(&dev_res.ok(), 0), 0b1);

    // SYSTEM_GET_P2P_CAPS with staged busPeerIds + busEgmPeerIds.
    let peer_addr = C;
    let egm_addr = C + 0x100;
    rig.put(peer_addr, &0u32.to_le_bytes());
    rig.put(egm_addr, &0u32.to_le_bytes());
    let mut caps_in = Nv0000CtrlSystemGetP2pCapsParams {
        gpu_count: 1,
        bus_peer_ids: NvP64(peer_addr),
        bus_egm_peer_ids: NvP64(egm_addr),
        ..Default::default()
    };
    caps_in.gpu_ids[0] = vgpu;
    let p2p_res = rig.control(
        root,
        root,
        c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS,
        &caps_in.to_bytes(),
    );
    assert_eq!(p2p_res.out.status, 0);
    let caps_out = Nv0000CtrlSystemGetP2pCapsParams::from_bytes(&p2p_res.ok()).unwrap();
    assert_eq!(caps_out.gpu_ids[0], vgpu);
    assert_eq!(caps_out.p2p_caps, 0x15);
    assert_eq!(caps_out.bus_peer_ids.0, peer_addr);
    assert_eq!(caps_out.bus_egm_peer_ids.0, egm_addr);
    assert_eq!(u32_at(&rig.get(peer_addr, 4), 0), 7);
    assert_eq!(u32_at(&rig.get(egm_addr, 4), 0), 9);

    // Unassigned host GPU id or gpuCount > 32 answered NV_ERR_INVALID_ARGUMENT without calling driver.
    let before = rig.dispatched();
    let mut bad_id = caps_in;
    bad_id.gpu_ids[0] = HOST_GPUS[0].gpu_id;
    assert_eq!(
        rig.control(
            root,
            root,
            c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS,
            &bad_id.to_bytes(),
        )
        .out
        .status,
        c::NV_ERR_INVALID_ARGUMENT
    );
    let mut bad_count = caps_in;
    bad_count.gpu_count = 33;
    assert_eq!(
        rig.control(
            root,
            root,
            c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS,
            &bad_count.to_bytes(),
        )
        .out
        .status,
        c::NV_ERR_INVALID_ARGUMENT
    );
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn exec_reg_ops_stages_ops_and_enforces_profiling_cap_and_client_target() {
    // Without PROFILING cap -> NV_ERR_NOT_SUPPORTED.
    let rig_np = Rig::new();
    let (root_np, _dev_np, sub_np) = setup_client_device_subdevice(&rig_np);
    let params_np = Nv2080CtrlGpuExecRegOpsParams {
        reg_op_count: 1,
        reg_ops: NvP64(C),
        ..Default::default()
    };
    assert_eq!(
        rig_np
            .control(
                root_np,
                sub_np,
                c::NV2080_CTRL_CMD_GPU_EXEC_REG_OPS,
                &params_np.to_bytes(),
            )
            .out
            .status,
        c::NV_ERR_NOT_SUPPORTED
    );

    // With PROFILING cap -> stages regOps, writes results back, restores pointer.
    let rig = Rig::with(
        CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::PROFILING),
        DRIVER_VERSION,
    );
    let (root, _dev, sub) = setup_client_device_subdevice(&rig);
    rig.hook(|request, buf| {
        if ((request & 0xFF) as u32) != c::NV_ESC_RM_CONTROL {
            return None;
        }
        let mut p = Nvos54Parameters::from_bytes(buf).unwrap();
        if p.cmd != c::NV2080_CTRL_CMD_GPU_EXEC_REG_OPS {
            return None;
        }
        let off = (p.params.0 - ARENA_BASE) as usize;
        let q = Nv2080CtrlGpuExecRegOpsParams::from_bytes(&buf[off..]).unwrap();
        assert_eq!(q.reg_op_count, 2);
        let ops_off = (q.reg_ops.0 - ARENA_BASE) as usize;
        for i in 0..2 {
            let mut op =
                Nv2080CtrlGpuRegOp::from_bytes(&buf[ops_off + i * Nv2080CtrlGpuRegOp::SIZE..])
                    .unwrap();
            op.reg_value_lo = 0xA000 + i as u32;
            op.write_bytes(&mut buf[ops_off + i * Nv2080CtrlGpuRegOp::SIZE..])
                .unwrap();
        }
        p.status = 0;
        p.write_bytes(buf).unwrap();
        Some(0)
    });

    let mut ops_in = Vec::new();
    ops_in.extend_from_slice(
        &Nv2080CtrlGpuRegOp {
            reg_offset: 0x100,
            ..Default::default()
        }
        .to_bytes(),
    );
    ops_in.extend_from_slice(
        &Nv2080CtrlGpuRegOp {
            reg_offset: 0x104,
            ..Default::default()
        }
        .to_bytes(),
    );
    rig.put(C, &ops_in);

    let params = Nv2080CtrlGpuExecRegOpsParams {
        h_client_target: NvHandle(root),
        reg_op_count: 2,
        reg_ops: NvP64(C),
        ..Default::default()
    };
    let res = rig.control(
        root,
        sub,
        c::NV2080_CTRL_CMD_GPU_EXEC_REG_OPS,
        &params.to_bytes(),
    );
    assert_eq!(res.out.status, 0);
    assert_eq!(
        u64_at(
            &res.ok(),
            offset_of!(Nv2080CtrlGpuExecRegOpsParams, reg_ops)
        ),
        C
    );
    let ops_out = rig.get(C, 2 * Nv2080CtrlGpuRegOp::SIZE);
    assert_eq!(
        Nv2080CtrlGpuRegOp::from_bytes(&ops_out)
            .unwrap()
            .reg_value_lo,
        0xA000
    );
    assert_eq!(
        Nv2080CtrlGpuRegOp::from_bytes(&ops_out[Nv2080CtrlGpuRegOp::SIZE..])
            .unwrap()
            .reg_value_lo,
        0xA001
    );

    // Foreign hClientTarget and oversized regOpCount fail closed before driver.
    let before = rig.dispatched();
    let req = nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    let foreign = Nv2080CtrlGpuExecRegOpsParams {
        h_client_target: NvHandle(0x9999_0001),
        reg_op_count: 1,
        reg_ops: NvP64(C),
        ..Default::default()
    };
    rig.put(B, &foreign.to_bytes());
    let call = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(sub),
        cmd: c::NV2080_CTRL_CMD_GPU_EXEC_REG_OPS,
        params: NvP64(B),
        params_size: Nv2080CtrlGpuExecRegOpsParams::SIZE as u32,
        ..Default::default()
    };
    rig.put(A, &call.to_bytes());
    assert!(matches!(
        rig.ioctl(&rig.ctl, req, Nvos54Parameters::SIZE),
        Err(PassthroughError::ValidationFailed(_))
    ));

    let too_many = Nv2080CtrlGpuExecRegOpsParams {
        h_client_target: NvHandle(root),
        reg_op_count: 2049, // 2049 * 32 > 65536
        reg_ops: NvP64(C),
        ..Default::default()
    };
    assert_eq!(
        rig.control(
            root,
            sub,
            c::NV2080_CTRL_CMD_GPU_EXEC_REG_OPS,
            &too_many.to_bytes(),
        )
        .out
        .status,
        c::NV_ERR_INVALID_ARGUMENT
    );
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn mig_partition_alloc_and_get_uuid_enforce_assigned_slice_and_cap_fds() {
    let mig_uuid = GpuUuid([
        0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
        0x88,
    ]);
    let mig = MigSliceAssignment {
        gi_id: 2,
        ci_id: 1,
        gi_cap_minor: 20,
        ci_cap_minor: 21,
        slice_profile: "1g.10gb".into(),
        mig_uuid,
        memory_bytes: 10 << 30,
    };
    let rig = Rig::configured(
        CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::MIG),
        DRIVER_VERSION,
        |gpu| {
            gpu.mig_slice = Some(mig);
        },
    );
    let gi_cap = rig.proxy.open_mig_cap(20, 0).unwrap();
    let ci_cap = rig.proxy.open_mig_cap(21, 0).unwrap();
    let mut map = BTreeMap::new();
    map.insert(10, rig.ctl.guest_fd);
    map.insert(20, gi_cap.guest_fd);
    map.insert(21, ci_cap.guest_fd);
    let fds = Table(map);

    let (root, _dev, sub) = setup_client_device_subdevice(&rig);
    let req_alloc = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);

    let expected_gi_broker = u64::from(gi_cap.broker_fd.0);
    let expected_ci_broker = u64::from(ci_cap.broker_fd.0);
    rig.hook(move |request, buf| {
        let nr = (request & 0xFF) as u32;
        if nr == c::NV_ESC_RM_ALLOC {
            let mut p = Nvos64Parameters::from_bytes(buf).unwrap();
            if p.h_class == c::AMPERE_SMC_PARTITION_REF.raw() {
                let off = (p.p_alloc_parms.0 - ARENA_BASE) as usize;
                let q = Nvc637AllocationParameters::from_bytes(&buf[off..]).unwrap();
                assert_eq!(q.swizz_id, 2);
                assert_eq!(q.cap_descriptor, expected_gi_broker);
                p.status = 0;
                p.write_bytes(buf).unwrap();
                return Some(0);
            }
            if p.h_class == c::AMPERE_SMC_EXEC_PARTITION_REF.raw() {
                let off = (p.p_alloc_parms.0 - ARENA_BASE) as usize;
                let q = Nvc638AllocationParameters::from_bytes(&buf[off..]).unwrap();
                assert_eq!(q.exec_partition_id, 1);
                assert_eq!(q.cap_descriptor, expected_ci_broker);
                p.status = 0;
                p.write_bytes(buf).unwrap();
                return Some(0);
            }
        }
        if nr == c::NV_ESC_RM_CONTROL {
            let mut p = Nvos54Parameters::from_bytes(buf).unwrap();
            if p.cmd == c::NVC637_CTRL_CMD_GET_UUID || p.cmd == c::NVC638_CTRL_CMD_GET_UUID {
                let off = (p.params.0 - ARENA_BASE) as usize;
                // Driver returns host-side UUID bytes; proxy must rewrite.
                buf[off..off + 16].copy_from_slice(&[0xEE; 16]);
                let host_str = b"MIG-eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee\0";
                buf[off + 16..off + 16 + 41].copy_from_slice(host_str);
                p.status = 0;
                p.write_bytes(buf).unwrap();
                return Some(0);
            }
        }
        None
    });

    // 1. Allocate GI partition ref (`AMPERE_SMC_PARTITION_REF`) with assigned GI ID + cap20 fd.
    let gi_params = Nvc637AllocationParameters {
        cap_descriptor: 20,
        swizz_id: 2,
    };
    rig.put(B, &gi_params.to_bytes());
    let alloc_gi = Nvos64Parameters {
        h_root: NvHandle(root),
        h_object_parent: NvHandle(sub),
        h_object_new: NvHandle(0x6371),
        h_class: c::AMPERE_SMC_PARTITION_REF.raw(),
        p_alloc_parms: NvP64(B),
        params_size: Nvc637AllocationParameters::SIZE as u32,
        ..Default::default()
    };
    rig.put(A, &alloc_gi.to_bytes());
    ioctl_fds(&rig, &rig.ctl, req_alloc, Nvos64Parameters::SIZE, &fds).unwrap();
    let gi_out = rig.get(B, Nvc637AllocationParameters::SIZE);
    assert_eq!(
        Nvc637AllocationParameters::from_bytes(&gi_out)
            .unwrap()
            .cap_descriptor,
        20,
        "guest capDescriptor must be restored"
    );

    // 2. Allocate CI exec partition ref (`AMPERE_SMC_EXEC_PARTITION_REF`) under GI ref.
    let ci_params = Nvc638AllocationParameters {
        cap_descriptor: 21,
        exec_partition_id: 1,
    };
    rig.put(B, &ci_params.to_bytes());
    let alloc_ci = Nvos64Parameters {
        h_root: NvHandle(root),
        h_object_parent: NvHandle(0x6371),
        h_object_new: NvHandle(0x6381),
        h_class: c::AMPERE_SMC_EXEC_PARTITION_REF.raw(),
        p_alloc_parms: NvP64(B),
        params_size: Nvc638AllocationParameters::SIZE as u32,
        ..Default::default()
    };
    rig.put(A, &alloc_ci.to_bytes());
    ioctl_fds(&rig, &rig.ctl, req_alloc, Nvos64Parameters::SIZE, &fds).unwrap();
    let ci_out = rig.get(B, Nvc638AllocationParameters::SIZE);
    assert_eq!(
        Nvc638AllocationParameters::from_bytes(&ci_out)
            .unwrap()
            .cap_descriptor,
        21
    );

    // 3. Query NVC637_CTRL_CMD_GET_UUID and NVC638_CTRL_CMD_GET_UUID -> rewritten to mig_uuid.
    let expected_str = format!(
        "MIG-{}\0",
        mig_uuid.to_string().strip_prefix("GPU-").unwrap()
    );
    for (handle, cmd) in [
        (0x6371u32, c::NVC637_CTRL_CMD_GET_UUID),
        (0x6381u32, c::NVC638_CTRL_CMD_GET_UUID),
    ] {
        let res = rig.control(root, handle, cmd, &[0u8; Nvc637CtrlGetUuidParams::SIZE]);
        assert_eq!(res.out.status, 0);
        let decoded = Nvc638CtrlGetUuidParams::from_bytes(&res.ok()).unwrap();
        assert_eq!(decoded.uuid, mig_uuid.0);
        assert_eq!(
            &decoded.uuid_str[..expected_str.len()],
            expected_str.as_bytes()
        );
    }

    // 4. Isolation negatives: wrong GI id, wrong CI cap fd, CI under subdevice, swapped UUID control.
    let before = rig.dispatched();
    let wrong_gi = Nvc637AllocationParameters {
        cap_descriptor: 20,
        swizz_id: 9,
    };
    rig.put(B, &wrong_gi.to_bytes());
    rig.put(A, &alloc_gi.to_bytes());
    assert!(matches!(
        ioctl_fds(&rig, &rig.ctl, req_alloc, Nvos64Parameters::SIZE, &fds),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // Using GI cap fd (20) for CI allocation (expects cap 21) fails closed.
    let wrong_cap = Nvc638AllocationParameters {
        cap_descriptor: 20,
        exec_partition_id: 1,
    };
    rig.put(B, &wrong_cap.to_bytes());
    let alloc_ci2 = Nvos64Parameters {
        h_object_new: NvHandle(0x6382),
        ..alloc_ci
    };
    rig.put(A, &alloc_ci2.to_bytes());
    assert!(matches!(
        ioctl_fds(&rig, &rig.ctl, req_alloc, Nvos64Parameters::SIZE, &fds),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // Allocating CI directly under SubDevice fails closed.
    let ci_under_sub = Nvos64Parameters {
        h_object_parent: NvHandle(sub),
        h_object_new: NvHandle(0x6383),
        ..alloc_ci
    };
    rig.put(B, &ci_params.to_bytes());
    rig.put(A, &ci_under_sub.to_bytes());
    assert!(matches!(
        ioctl_fds(&rig, &rig.ctl, req_alloc, Nvos64Parameters::SIZE, &fds),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // Querying NVC638_CTRL_CMD_GET_UUID on GI handle answers NV_ERR_OBJECT_NOT_FOUND.
    assert_eq!(
        rig.control(
            root,
            0x6371,
            c::NVC638_CTRL_CMD_GET_UUID,
            &[0u8; Nvc638CtrlGetUuidParams::SIZE],
        )
        .out
        .status,
        c::NV_ERR_OBJECT_NOT_FOUND
    );
    assert_eq!(rig.dispatched(), before);
}

#[cfg(target_os = "linux")]
#[test]
fn live_nvidia_step5_controls_on_hardware() {
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use real_rm::{MEM_BASE, MEM_LEN};
    use rvisor_warden_gpu::abi::structs::{
        Nv0000CtrlGpuAttachIdsParams, Nv0000CtrlGpuGetProbedIdsParamsV580, NvIoctlCardInfo,
        Nvos00Parameters,
    };
    use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion};
    use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
    use rvisor_warden_gpu::nvidia::{HostGpuConfig, NvidiaProxy};
    use rvisor_warden_gpu::passthrough::{AtomicGuestMemory, GuestMemory};
    use rvisor_warden_gpuio::client::BrokerClient;
    use rvisor_warden_gpuio::server::{BrokerConfig, BrokerServer};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let require = std::env::var("RVISOR_REQUIRE_NVIDIA").is_ok_and(|v| v == "1");
    if !Path::new("/dev/nvidiactl").exists() || !Path::new("/dev/nvidia0").exists() {
        assert!(
            !require,
            "RVISOR_REQUIRE_NVIDIA=1 set, but /dev/nvidiactl or /dev/nvidia0 is missing"
        );
        return;
    }

    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("rvisor-step5-live-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    struct DirGuard(std::path::PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _guard = DirGuard(tmp.clone());

    let sock = tmp.join("broker.sock");
    let mut cfg = BrokerConfig::new(&sock);
    cfg.allowed_prefixes = vec![
        "/dev/nvidiactl".into(),
        "/dev/nvidia0".into(),
        "/dev/null".into(),
    ];
    let server = BrokerServer::bind(cfg).unwrap();
    let shutdown = server.shutdown_handle();
    let server_thread = std::thread::spawn(move || {
        let _ = server.run();
    });
    let client = BrokerClient::connect(&sock).unwrap();
    let transport = GpuioBrokerTransport::from_client(client);

    // Probe real card 0 gpu_id via NV_ESC_CARD_INFO.
    let probe_fd = transport.client().open_device("/dev/nvidiactl", 2).unwrap();
    let card_len = 32 * NvIoctlCardInfo::SIZE;
    let card_req = nv_iowr(c::NV_ESC_CARD_INFO, card_len);
    let mut lease = transport.client().arena().alloc(card_len).unwrap();
    lease.write(0, &vec![0u8; card_len]).unwrap();
    let res = transport
        .client()
        .ioctl(probe_fd, card_req, lease.offset() as u64, card_len as u32)
        .unwrap();
    assert_eq!(res.ret, 0);
    let mut card_bytes = vec![0u8; card_len];
    lease.read(0, &mut card_bytes).unwrap();
    drop(lease);
    let _ = transport.client().close_fd(probe_fd);

    let host_gpu_id = card_bytes
        .as_chunks::<{ NvIoctlCardInfo::SIZE }>()
        .0
        .iter()
        .filter_map(|chunk| NvIoctlCardInfo::from_bytes(chunk).ok())
        .find(|card| card.valid != 0 && card.minor_number == 0)
        .map(|card| card.gpu_id)
        .expect("card 0 not found in NV_ESC_CARD_INFO");

    let driver_ver = std::fs::read_to_string("/proc/driver/nvidia/version")
        .ok()
        .and_then(|text| {
            text.split_whitespace()
                .find_map(|tok| DriverVersion::parse(tok).ok())
        })
        .unwrap_or(DriverVersion::new(580, 196, 11));
    let abi = DriverAbi::for_version(driver_ver, true).unwrap_or_else(|_| {
        let newest = DriverAbi::version_nodes()
            .iter()
            .map(|n| n.version)
            .filter(|v| v.major == driver_ver.major)
            .max()
            .expect("matching major-branch ABI profile");
        DriverAbi::for_version(newest, true).unwrap()
    });

    let gpu_cfg = HostGpuConfig {
        host_minor: 0,
        host_gpu_id,
        pci_domain: 0,
        pci_bus: 0,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0,
        model_name: "Live NVIDIA GPU".into(),
        driver_version: driver_ver.to_string(),
        uuid: GpuUuid([0xAB; 16]),
        total_vram_bytes: 0,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    };
    let proxy = NvidiaProxy::with_driver_abi(
        transport,
        vec![gpu_cfg],
        CapabilityMask::DEFAULT_COMPUTE,
        abi,
    );
    let ctl = proxy.open_ctl(2).unwrap();
    let mem = AtomicGuestMemory::new(MEM_BASE, MEM_LEN);
    let fds = Table(BTreeMap::new());

    let live_ioctl = |request: u64, len: usize| {
        proxy
            .ioctl_with_fds(
                IoctlCaller::Guest,
                ctl.guest_fd,
                request,
                A,
                len,
                &mem,
                &fds,
            )
            .unwrap()
    };

    // 1. Allocate root RM client on real nvidia.ko.
    let req_alloc = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);
    let req_ctl = nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    let p_root = Nvos64Parameters {
        h_class: c::NV01_ROOT_CLIENT.raw(),
        ..Default::default()
    };
    mem.write_bytes(A, &p_root.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_alloc, Nvos64Parameters::SIZE), 0);
    let mut alloc_out = [0u8; Nvos64Parameters::SIZE];
    mem.read_bytes(A, &mut alloc_out).unwrap();
    let root_out = Nvos64Parameters::from_bytes(&alloc_out).unwrap();
    assert_eq!(root_out.status, 0);
    let root = root_out.h_object_new.0;

    // 2. NV0000_CTRL_CMD_GPU_GET_PROBED_IDS + ATTACH_IDS + GET_ID_INFO_V2 + NV01_DEVICE_0 + GET_DEVICE_IDS.
    let _gpu_fd = proxy.open_gpu(0, 2).unwrap();
    let probed_len = Nv0000CtrlGpuGetProbedIdsParamsV580::SIZE;
    mem.write_bytes(B, &vec![0u8; probed_len]).unwrap();
    let p_probed = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(root),
        cmd: c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
        params: NvP64(B),
        params_size: probed_len as u32,
        ..Default::default()
    };
    mem.write_bytes(A, &p_probed.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_ctl, Nvos54Parameters::SIZE), 0);

    let vgpu = proxy.assigned_gpus()[0].virtual_gpu_id;
    let mut attach = Nv0000CtrlGpuAttachIdsParams {
        gpu_ids: [c::NV0000_CTRL_GPU_INVALID_ID; 32],
        failed_id: 0,
    };
    attach.gpu_ids[0] = vgpu;
    mem.write_bytes(B, &attach.to_bytes()).unwrap();
    let p_attach = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(root),
        cmd: c::NV0000_CTRL_CMD_GPU_ATTACH_IDS,
        params: NvP64(B),
        params_size: Nv0000CtrlGpuAttachIdsParams::SIZE as u32,
        ..Default::default()
    };
    mem.write_bytes(A, &p_attach.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_ctl, Nvos54Parameters::SIZE), 0);
    let mut ctl_hdr = [0u8; Nvos54Parameters::SIZE];
    mem.read_bytes(A, &mut ctl_hdr).unwrap();
    assert_eq!(Nvos54Parameters::from_bytes(&ctl_hdr).unwrap().status, 0);

    let id_info = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id: vgpu,
        ..Default::default()
    };
    mem.write_bytes(B, &id_info.to_bytes()).unwrap();
    let p_id_info = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(root),
        cmd: c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        params: NvP64(B),
        params_size: Nv0000CtrlGpuGetIdInfoV2Params::SIZE as u32,
        ..Default::default()
    };
    mem.write_bytes(A, &p_id_info.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_ctl, Nvos54Parameters::SIZE), 0);
    mem.read_bytes(A, &mut ctl_hdr).unwrap();
    assert_eq!(Nvos54Parameters::from_bytes(&ctl_hdr).unwrap().status, 0);

    let dev_params = Nv0080AllocParameters {
        device_id: 0,
        ..Default::default()
    };
    mem.write_bytes(B, &dev_params.to_bytes()).unwrap();
    let p_dev = Nvos64Parameters {
        h_root: NvHandle(root),
        h_object_parent: NvHandle(root),
        h_object_new: NvHandle(0xD001),
        h_class: c::NV01_DEVICE_0.raw(),
        p_alloc_parms: NvP64(B),
        params_size: Nv0080AllocParameters::SIZE as u32,
        ..Default::default()
    };
    mem.write_bytes(A, &p_dev.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_alloc, Nvos64Parameters::SIZE), 0);
    mem.read_bytes(A, &mut alloc_out).unwrap();
    assert_eq!(Nvos64Parameters::from_bytes(&alloc_out).unwrap().status, 0);

    mem.write_bytes(B, &0u32.to_le_bytes()).unwrap();
    let p_dev_ids = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(root),
        cmd: c::NV0000_CTRL_CMD_GPU_GET_DEVICE_IDS,
        params: NvP64(B),
        params_size: 4,
        ..Default::default()
    };
    mem.write_bytes(A, &p_dev_ids.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_ctl, Nvos54Parameters::SIZE), 0);
    mem.read_bytes(A, &mut ctl_hdr).unwrap();
    assert_eq!(Nvos54Parameters::from_bytes(&ctl_hdr).unwrap().status, 0);
    let mut mask_bytes = [0u8; 4];
    mem.read_bytes(B, &mut mask_bytes).unwrap();
    let dev_mask = u32::from_le_bytes(mask_bytes);
    assert_eq!(dev_mask, 0b1, "only virtual device 0 should appear");

    // 3. NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS with staged busPeerIds buffer.
    mem.write_bytes(C, &0xFFFF_FFFFu32.to_le_bytes()).unwrap();
    let mut p2p = Nv0000CtrlSystemGetP2pCapsParams {
        gpu_count: 1,
        bus_peer_ids: NvP64(C),
        ..Default::default()
    };
    p2p.gpu_ids[0] = vgpu;
    mem.write_bytes(B, &p2p.to_bytes()).unwrap();
    let p_p2p = Nvos54Parameters {
        h_client: NvHandle(root),
        h_object: NvHandle(root),
        cmd: c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS,
        params: NvP64(B),
        params_size: Nv0000CtrlSystemGetP2pCapsParams::SIZE as u32,
        ..Default::default()
    };
    mem.write_bytes(A, &p_p2p.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_ctl, Nvos54Parameters::SIZE), 0);
    mem.read_bytes(A, &mut ctl_hdr).unwrap();
    let p2p_status = Nvos54Parameters::from_bytes(&ctl_hdr).unwrap().status;
    assert_eq!(p2p_status, 0, "SYSTEM_GET_P2P_CAPS failed on nvidia.ko");
    let mut p2p_out_bytes = [0u8; Nv0000CtrlSystemGetP2pCapsParams::SIZE];
    mem.read_bytes(B, &mut p2p_out_bytes).unwrap();
    let p2p_out = Nv0000CtrlSystemGetP2pCapsParams::from_bytes(&p2p_out_bytes).unwrap();
    assert_eq!(p2p_out.gpu_ids[0], vgpu);
    assert_eq!(p2p_out.bus_peer_ids.0, C);

    // 4. NV_ESC_RM_GET_EVENT_DATA on /dev/nvidiactl (no event queued -> clean RM status, pEvent restored).
    let req_ev = nv_iowr(c::NV_ESC_RM_GET_EVENT_DATA, Nvos41Parameters::SIZE);
    mem.write_bytes(B, &[0u8; NvUnixEvent::SIZE]).unwrap();
    let p_ev = Nvos41Parameters {
        p_event: NvP64(B),
        more_events: 0,
        status: 0,
    };
    mem.write_bytes(A, &p_ev.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_ev, Nvos41Parameters::SIZE), 0);
    let mut ev_hdr = [0u8; Nvos41Parameters::SIZE];
    mem.read_bytes(A, &mut ev_hdr).unwrap();
    let ev_out = Nvos41Parameters::from_bytes(&ev_hdr).unwrap();
    assert_eq!(ev_out.p_event.0, B);
    assert_ne!(
        ev_out.status, 0,
        "empty event queue on /dev/nvidiactl should return non-zero RM status"
    );

    // 5. Free root client cleanly.
    let req_free = nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE);
    let p_free = Nvos00Parameters {
        h_root: NvHandle(root),
        h_object_parent: NvHandle(root),
        h_object_old: NvHandle(root),
        status: 0,
    };
    mem.write_bytes(A, &p_free.to_bytes()).unwrap();
    assert_eq!(live_ioctl(req_free, Nvos00Parameters::SIZE), 0);

    eprintln!(
        "live_nvidia_step5_controls_on_hardware: PASS (device_mask=0x{dev_mask:x}, p2p_status=0x{p2p_status:x}, empty_event_status=0x{:x})",
        ev_out.status
    );
    drop(proxy);
    shutdown.shutdown();
    let _ = server_thread.join();
}
