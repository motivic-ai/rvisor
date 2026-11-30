#![forbid(unsafe_code)]

//! Real-layout `NV_ESC_RM_CONTROL` enumeration, identity and pointer-bearing controls
//! against a driver stand-in that speaks the real layouts: the driver sees host ids and
//! broker pointers only, the guest sees its assigned GPU under virtual ids only.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::mem::offset_of;
use std::sync::atomic::Ordering;

use real_rm::{
    ARENA_BASE, ASSIGNED, B, C, HOST_GPUS, INVALID_ID, Rig, ids_of, u64_at, uuid_string,
};
use rvisor_warden_gpu::abi::NvP64;
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuAttachIdsParams, Nv0000CtrlGpuGetIdInfoParams, Nv0000CtrlGpuGetIdInfoV2Params,
    Nv0000CtrlGpuGetPciInfoParams, Nv0000CtrlGpuGetProbedIdsParamsV580,
    Nv0000CtrlGpuGetUuidFromGpuIdParams, Nv0000CtrlGpuGetUuidInfoParams,
    Nv0000CtrlSystemGetBuildVersionParams, Nv0080AllocParameters,
    Nv0080CtrlFifoGetChannellistParams, Nv2080CtrlGrGetInfoParams, Nvos54Parameters,
    Nvos56Parameters,
};
use rvisor_warden_gpu::nvidia::DeniedCall;
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};

const NESTED: usize = 64;

fn ids_param(ids: &[u32], len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = ids.iter().flat_map(|i| i.to_le_bytes()).collect();
    while v.len() < len {
        v.extend(INVALID_ID.to_le_bytes());
    }
    v
}

/// Nested parameters as the driver received them in the last call.
fn driver_params(rig: &Rig, len: usize) -> Vec<u8> {
    let seen = rig.last_seen().block;
    let at = (u64_at(&seen, offset_of!(Nvos54Parameters, params)) - ARENA_BASE) as usize;
    assert_eq!(at, NESTED);
    seen[at..at + len].to_vec()
}

fn id_info_v2(rig: &Rig, client: u32, gpu_id: u32) -> real_rm::Control {
    let q = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id,
        ..Default::default()
    };
    rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        &q.to_bytes(),
    )
}

#[test]
fn probed_and_attached_ids_list_only_the_assigned_gpu_by_virtual_id() {
    let rig = Rig::new();
    let client = rig.client();
    let vid = rig.virtual_gpu_id();
    let size = Nv0000CtrlGpuGetProbedIdsParamsV580::SIZE;
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
            &vec![0; size],
        )
        .ok();
    let excluded = offset_of!(Nv0000CtrlGpuGetProbedIdsParamsV580, excluded_gpu_ids);
    assert_eq!(ids_of(&out[..excluded]), [vid]);
    assert_eq!(ids_of(&out[excluded..2 * excluded]), [] as [u32; 0]);

    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
            &[0; 128],
        )
        .ok();
    assert_eq!(ids_of(&out), [vid]);
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);

    // `paramsSize` must be the struct's.
    let before = rig.dispatched();
    let r = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        &[0; 64],
    );
    assert!(r.ret.is_err());
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn id_info_names_the_host_gpu_to_the_driver_and_unlocks_the_device() {
    let rig = Rig::new();
    let client = rig.client();
    let vid = rig.virtual_gpu_id();

    // A host id that is not assigned is unknown, as the driver would say.
    let before = rig.dispatched();
    let r = id_info_v2(&rig, client, HOST_GPUS[0].gpu_id);
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_INVALID_ARGUMENT));
    assert_eq!(rig.dispatched(), before);

    let out =
        Nv0000CtrlGpuGetIdInfoV2Params::from_bytes(&id_info_v2(&rig, client, vid).ok()).unwrap();
    let seen = Nv0000CtrlGpuGetIdInfoV2Params::from_bytes(&driver_params(&rig, 32)).unwrap();
    assert_eq!(seen.gpu_id, ASSIGNED.gpu_id);
    assert_eq!(
        (out.gpu_id, out.device_instance, out.gpu_instance),
        (vid, 0, 0)
    );

    // The device the guest calls 0 is the host instance the driver reported.
    let dev = Nv0080AllocParameters::default().to_bytes();
    let a = rig.alloc(client, client, 0xD0, c::NV01_DEVICE_0.raw(), Some(&dev));
    assert_eq!(a.handle(), 0xD0);
    assert_eq!(*rig.driver().devices.lock().unwrap(), [ASSIGNED.instance]);
    assert_eq!(
        Nv0080AllocParameters::from_bytes(&a.params)
            .unwrap()
            .device_id,
        0
    );
    let mut other = dev.clone();
    other[..4].copy_from_slice(&1u32.to_le_bytes());
    assert!(
        rig.alloc(client, client, 0xD1, c::NV01_DEVICE_0.raw(), Some(&other))
            .ret
            .is_err()
    );

    let sub = rig.alloc(client, 0xD0, 0x5D, c::NV20_SUBDEVICE_0.raw(), Some(&[0; 4]));
    assert_eq!(sub.handle(), 0x5D);
    assert_eq!(
        rig.proxy.with_object_tree(|t| t
            .get(RmClientHandle(client), RmObjectHandle(0x5D))
            .map(|n| n.kind)),
        Some(RmObjectKind::SubDevice {
            virtual_gpu_index: 0
        })
    );

    // The older layout carries `szName`, which reaches the driver null.
    let q = Nv0000CtrlGpuGetIdInfoParams {
        gpu_id: vid,
        sz_name: NvP64(C),
        ..Default::default()
    };
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_ID_INFO,
            &q.to_bytes(),
        )
        .ok();
    let out = Nv0000CtrlGpuGetIdInfoParams::from_bytes(&out).unwrap();
    assert_eq!(
        (out.gpu_id, out.device_instance, out.sz_name.0),
        (vid, 0, C)
    );
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);
}

#[test]
fn attach_and_detach_name_host_ids_and_all_means_the_assigned_gpus() {
    let rig = Rig::new();
    let client = rig.client();
    let vid = rig.virtual_gpu_id();
    let attach = |ids: &[u32]| {
        rig.driver().attached.lock().unwrap().clear();
        let r = rig.control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_ATTACH_IDS,
            &ids_param(ids, Nv0000CtrlGpuAttachIdsParams::SIZE),
        );
        let seen: Vec<u32> = rig
            .driver()
            .attached
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|&id| id != INVALID_ID)
            .collect();
        (r, seen)
    };
    let (r, seen) = attach(&[vid]);
    assert_eq!(ids_of(&r.ok()[..128]), [vid]);
    assert_eq!(seen, [ASSIGNED.gpu_id]);
    let (r, seen) = attach(&[c::NV0000_CTRL_GPU_ATTACH_ALL_PROBED_IDS]);
    r.ok();
    assert_eq!(seen, [ASSIGNED.gpu_id]);

    let before = rig.dispatched();
    let (r, _) = attach(&[vid + 7]);
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_INVALID_ARGUMENT));
    assert_eq!(rig.dispatched(), before);

    rig.driver().attached.lock().unwrap().clear();
    rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_DETACH_IDS,
        &ids_param(&[vid], 128),
    )
    .ok();
    let seen = rig.driver().attached.lock().unwrap().clone();
    assert_eq!(ids_of(&ids_param(&seen, 128)), [ASSIGNED.gpu_id]);
}

#[test]
fn pci_and_uuid_queries_answer_for_the_assigned_gpu_only() {
    let rig = Rig::new();
    let client = rig.client();
    let vid = rig.virtual_gpu_id();

    let q = Nv0000CtrlGpuGetPciInfoParams {
        gpu_id: vid,
        ..Default::default()
    };
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_PCI_INFO,
            &q.to_bytes(),
        )
        .ok();
    let out = Nv0000CtrlGpuGetPciInfoParams::from_bytes(&out).unwrap();
    assert_eq!((out.gpu_id, out.bus), (vid, 0x10 + ASSIGNED.minor as u16));

    let q = Nv0000CtrlGpuGetUuidFromGpuIdParams {
        gpu_id: vid,
        ..Default::default()
    };
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
            &q.to_bytes(),
        )
        .ok();
    let out = Nv0000CtrlGpuGetUuidFromGpuIdParams::from_bytes(&out).unwrap();
    assert_eq!(out.gpu_id, vid);
    assert!(out.gpu_uuid.starts_with(&uuid_string(&ASSIGNED.uuid)));

    let by_uuid = |uuid: &[u8; 16]| {
        let mut q = Nv0000CtrlGpuGetUuidInfoParams::default();
        let s = uuid_string(uuid);
        q.gpu_uuid[..s.len()].copy_from_slice(&s);
        rig.control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_UUID_INFO,
            &q.to_bytes(),
        )
    };
    let out = Nv0000CtrlGpuGetUuidInfoParams::from_bytes(&by_uuid(&ASSIGNED.uuid).ok()).unwrap();
    assert_eq!((out.gpu_id, out.device_instance), (vid, 0));
    // The driver knows the other GPU; the guest is told it does not exist.
    let r = by_uuid(&HOST_GPUS[0].uuid);
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_OBJECT_NOT_FOUND));
    let out = Nv0000CtrlGpuGetUuidInfoParams::from_bytes(&r.params).unwrap();
    assert_eq!((out.gpu_id, out.device_instance), (0, 0));
}

#[test]
fn build_version_stages_three_capped_string_buffers() {
    let rig = Rig::new();
    let client = rig.client();
    type P = Nv0000CtrlSystemGetBuildVersionParams;
    let q = P {
        size_of_strings: 0x1000,
        p_driver_version_buffer: NvP64(C),
        p_version_buffer: NvP64(C + 0x1000),
        p_title_buffer: NvP64(C + 0x2000),
        ..Default::default()
    };
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION,
            &q.to_bytes(),
        )
        .ok();
    let out = P::from_bytes(&out).unwrap();
    assert_eq!(
        (
            out.p_driver_version_buffer.0,
            out.p_version_buffer.0,
            out.p_title_buffer.0
        ),
        (C, C + 0x1000, C + 0x2000)
    );
    assert_eq!(out.size_of_strings, 256);
    assert!(rig.get(C, 16).starts_with(b"580.196.11\0"));
    assert!(rig.get(C + 0x2000, 8).starts_with(b"NVIDIA\0"));
    let seen = driver_params(&rig, P::SIZE);
    for off in [
        offset_of!(P, p_driver_version_buffer),
        offset_of!(P, p_version_buffer),
        offset_of!(P, p_title_buffer),
    ] {
        let ptr = u64_at(&seen, off);
        assert!(ptr > ARENA_BASE + NESTED as u64, "0x{ptr:x}");
    }
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);

    // Any null buffer: none reaches the driver. No size with buffers: refused.
    let one_null = P {
        p_version_buffer: NvP64(0),
        ..q
    };
    rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION,
        &one_null.to_bytes(),
    )
    .ok();
    let seen = driver_params(&rig, P::SIZE);
    assert_eq!(u64_at(&seen, offset_of!(P, p_driver_version_buffer)), 0);
    let no_size = P {
        size_of_strings: 0,
        ..q
    };
    let before = rig.dispatched();
    let r = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION,
        &no_size.to_bytes(),
    );
    assert!(r.ret.is_err());
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn gsp_controls_pass_and_unknown_controls_answer_not_supported() {
    let rig = Rig::new();
    let client = rig.client();
    // Legacy GSS and NV2081_BINAPI commands are not in the tables; the GSP takes them whole.
    for cmd in [0x2080_8159, 0x2081_0108] {
        let before = rig.dispatched();
        let r = rig.control(client, 0xBEEF, cmd, &[7; 16]);
        assert_eq!(r.ok(), [7; 16]);
        assert_eq!(rig.dispatched(), before + 1);
        assert_eq!(driver_params(&rig, 16), [7; 16]);
    }
    let before = rig.dispatched();
    let r = rig.control(client, 0xBEEF, 0x2080_7777, &[7; 16]);
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_NOT_SUPPORTED));
    let r = rig.control(client, 0xBEEF, 0x2080_7777, &[7; 16]);
    assert_eq!(r.out.status, c::NV_ERR_NOT_SUPPORTED);
    assert_eq!(rig.dispatched(), before);
    assert!(
        rig.proxy
            .denied_calls()
            .contains(&(DeniedCall::Control(0x2080_7777), 2))
    );
    // Size 0 must come with a null pointer, and the cap holds.
    let p = Nvos54Parameters {
        h_client: rvisor_warden_gpu::abi::NvHandle(client),
        cmd: 0x2080_8159,
        params: NvP64(B),
        ..Default::default()
    };
    rig.put(real_rm::A, &p.to_bytes());
    assert!(
        rig.ioctl(&rig.ctl, real_rm::nv_iowr(c::NV_ESC_RM_CONTROL, 32), 32)
            .is_err()
    );
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn list_controls_stage_each_array_and_restore_the_guest_pointers() {
    let rig = Rig::new();
    let client = rig.client();
    let info: Vec<u8> = (1u32..=3)
        .flat_map(|i| [i, 0])
        .flat_map(u32::to_le_bytes)
        .collect();
    rig.put(C, &info);
    let q = Nv2080CtrlGrGetInfoParams {
        gr_info_list_size: 3,
        gr_info_list: NvP64(C),
        ..Default::default()
    };
    let out = rig
        .control(client, 0x5D, c::NV2080_CTRL_CMD_GR_GET_INFO, &q.to_bytes())
        .ok();
    assert_eq!(
        u64_at(&out, offset_of!(Nv2080CtrlGrGetInfoParams, gr_info_list)),
        C
    );
    let got: Vec<u32> = rig
        .get(C, 24)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect();
    assert_eq!(got, [1, 0x101, 2, 0x102, 3, 0x103]);
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);

    // A zero count reaches the driver with a null list.
    let empty = Nv2080CtrlGrGetInfoParams {
        gr_info_list_size: 0,
        ..q
    };
    rig.control(
        client,
        0x5D,
        c::NV2080_CTRL_CMD_GR_GET_INFO,
        &empty.to_bytes(),
    )
    .ok();
    let seen = driver_params(&rig, Nv2080CtrlGrGetInfoParams::SIZE);
    assert_eq!(
        u64_at(&seen, offset_of!(Nv2080CtrlGrGetInfoParams, gr_info_list)),
        0
    );

    // Two arrays of one count.
    rig.put(C, &[7u32, 8].map(u32::to_le_bytes).concat());
    rig.put(C + 0x100, &[9u32, 10].map(u32::to_le_bytes).concat());
    let q = Nv0080CtrlFifoGetChannellistParams {
        num_channels: 2,
        p_channel_handle_list: NvP64(C),
        p_channel_list: NvP64(C + 0x100),
    };
    rig.control(
        client,
        0xD0,
        c::NV0080_CTRL_CMD_FIFO_GET_CHANNELLIST,
        &q.to_bytes(),
    )
    .ok();
    assert_eq!(
        rig.get(C, 8),
        [0x107u32, 0x108].map(u32::to_le_bytes).concat()
    );
    assert_eq!(
        rig.get(C + 0x100, 8),
        [0x109u32, 0x10A].map(u32::to_le_bytes).concat()
    );
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);
}

#[test]
fn share_policy_gid_and_mapping_info_forward_and_numa_info_is_refused() {
    let rig = Rig::new();
    let client = rig.client();
    let abi = rig.proxy.driver_abi().unwrap();
    for cmd in [
        c::NV0000_CTRL_CMD_CLIENT_SET_INHERITED_SHARE_POLICY,
        c::NV2080_CTRL_CMD_GPU_GET_GID_INFO,
    ] {
        let size = abi.rm_control(cmd).unwrap().max_payload as usize;
        let before = rig.dispatched();
        rig.control(client, client, cmd, &vec![0; size]).ok();
        assert_eq!(rig.dispatched(), before + 1, "cmd 0x{cmd:x}");
    }

    let before = rig.dispatched();
    let numa = 560;
    assert!(
        rig.ioctl(&rig.gpu, real_rm::nv_iowr(c::NV_ESC_NUMA_INFO, numa), numa)
            .is_err()
    );
    assert_eq!(rig.dispatched(), before);
    assert!(rig.proxy.denied_calls().is_empty());

    let size = Nvos56Parameters::SIZE;
    rig.put(real_rm::A, &vec![0; size]);
    assert_eq!(
        rig.ioctl(
            &rig.ctl,
            real_rm::nv_iowr(c::NV_ESC_RM_UPDATE_DEVICE_MAPPING_INFO, size),
            size
        ),
        Ok(0)
    );
    assert_eq!(rig.dispatched(), before + 1);
}

#[test]
fn boost_groups_active_devices_and_p2p_matrix_name_assigned_gpus_only() {
    use rvisor_warden_gpu::abi::structs::{
        Nv0000CtrlGpuActiveDevice, Nv0000CtrlGpuGetActiveDeviceIdsParams,
        Nv0000CtrlSystemGetP2pCapsMatrixParams, Nv0000SyncGpuBoostGroupConfig,
        Nv0000SyncGpuBoostGroupInfoParams,
    };
    type A = Nv0000CtrlGpuGetActiveDeviceIdsParams;
    type D = Nv0000CtrlGpuActiveDevice;
    type Bg = Nv0000SyncGpuBoostGroupInfoParams;
    type G = Nv0000SyncGpuBoostGroupConfig;
    let rig = Rig::new();
    let client = rig.client();
    let vid = rig.virtual_gpu_id();
    let put =
        |buf: &mut [u8], off: usize, v: u32| buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    rig.hook(move |req, buf| {
        if (req & 0xFF) as u32 != c::NV_ESC_RM_CONTROL {
            return None;
        }
        let cmd = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let n = &mut buf[NESTED..];
        match cmd {
            c::NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS => {
                put(n, offset_of!(A, num_devices), 3);
                for (i, g) in HOST_GPUS.iter().enumerate() {
                    put(
                        n,
                        offset_of!(A, devices) + i * D::SIZE + offset_of!(D, gpu_id),
                        g.gpu_id,
                    );
                }
            }
            c::NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO => {
                put(n, offset_of!(Bg, group_count), 2);
                let g0 = offset_of!(Bg, p_boost_groups);
                let g1 = g0 + G::SIZE;
                put(n, g0 + offset_of!(G, gpu_count), 1);
                put(n, g0 + offset_of!(G, gpu_ids), ASSIGNED.gpu_id);
                put(n, g1 + offset_of!(G, gpu_count), 2);
                put(n, g1 + offset_of!(G, gpu_ids), HOST_GPUS[0].gpu_id);
                put(n, g1 + offset_of!(G, gpu_ids) + 4, ASSIGNED.gpu_id);
            }
            _ => return None,
        }
        Some(0)
    });

    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_ACTIVE_DEVICE_IDS,
            &vec![0; A::SIZE],
        )
        .ok();
    let out = A::from_bytes(&out).unwrap();
    assert_eq!(
        (
            out.num_devices,
            out.devices[0].gpu_id,
            out.devices[1].gpu_id
        ),
        (1, vid, 0)
    );

    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_SYNC_GPU_BOOST_GROUP_INFO,
            &vec![0; Bg::SIZE],
        )
        .ok();
    let out = Bg::from_bytes(&out).unwrap();
    assert_eq!(out.group_count, 1);
    assert_eq!(
        (
            out.p_boost_groups[0].gpu_count,
            ids_of(&ids_param(&out.p_boost_groups[0].gpu_ids, 128))
        ),
        (1, vec![vid])
    );
    assert_eq!(out.p_boost_groups[1].gpu_count, 0);

    type M = Nv0000CtrlSystemGetP2pCapsMatrixParams;
    let mut q = M {
        grp_a_count: 1,
        grp_b_count: 1,
        ..Default::default()
    };
    q.gpu_id_grp_a[0] = vid;
    q.gpu_id_grp_b[0] = vid;
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX,
            &q.to_bytes(),
        )
        .ok();
    let seen = M::from_bytes(&driver_params(&rig, M::SIZE)).unwrap();
    assert_eq!(
        (seen.gpu_id_grp_a[0], seen.gpu_id_grp_b[0]),
        (ASSIGNED.gpu_id, ASSIGNED.gpu_id)
    );
    assert_eq!(M::from_bytes(&out).unwrap().gpu_id_grp_a[0], vid);
    q.gpu_id_grp_b[0] = HOST_GPUS[0].gpu_id;
    let before = rig.dispatched();
    let r = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX,
        &q.to_bytes(),
    );
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_INVALID_ARGUMENT));
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn nvlink_status_reaches_the_guest_only_without_links() {
    let rig = Rig::new();
    let client = rig.client();
    let cmd = c::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS;
    let size = rig
        .proxy
        .driver_abi()
        .unwrap()
        .rm_control(cmd)
        .unwrap()
        .max_payload as usize;
    rig.control(client, 0x5D, cmd, &vec![0; size]).ok();
    rig.hook(move |req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL).then(|| {
            buf[NESTED..NESTED + 4].copy_from_slice(&1u32.to_le_bytes());
            buf[NESTED + 100] = 0xEE;
            0
        })
    });
    let r = rig.control(client, 0x5D, cmd, &vec![0; size]);
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_NOT_SUPPORTED));
    assert!(r.params.iter().all(|&b| b == 0));
}

#[test]
fn guest_uuid_and_pci_location_replace_the_hosts_everywhere_the_driver_reports_them() {
    use rvisor_warden_gpu::abi::structs::{Nv2080CtrlGpuGetGidInfoParams, NvIoctlCardInfo};
    use rvisor_warden_gpu::nvidia::{GpuUuid, PciLocation};
    use rvisor_warden_gpu::passthrough::CapabilityMask;
    const GUEST: [u8; 16] = [0x6A; 16];
    let pci = PciLocation {
        domain: 0,
        bus: 0x41,
        slot: 0,
        function: 0,
    };
    let rig = Rig::configured(
        CapabilityMask::DEFAULT_COMPUTE,
        real_rm::DRIVER_VERSION,
        |g| {
            g.guest_uuid = Some(GpuUuid(GUEST));
            g.guest_pci = Some(pci);
        },
    );
    let client = rig.client();
    let vid = rig.virtual_gpu_id();

    let len = 32 * NvIoctlCardInfo::SIZE;
    rig.put(real_rm::A, &vec![0; len]);
    let req = real_rm::nv_iowr(c::NV_ESC_CARD_INFO, len);
    assert_eq!(rig.ioctl(&rig.ctl, req, len), Ok(0));
    let card = NvIoctlCardInfo::from_bytes(&rig.get(real_rm::A, NvIoctlCardInfo::SIZE)).unwrap();
    assert_eq!(
        (card.pci_info.domain, card.pci_info.bus, card.pci_info.slot),
        (0, 0x41, 0)
    );

    let q = Nv0000CtrlGpuGetPciInfoParams {
        gpu_id: vid,
        ..Default::default()
    };
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_PCI_INFO,
            &q.to_bytes(),
        )
        .ok();
    let out = Nv0000CtrlGpuGetPciInfoParams::from_bytes(&out).unwrap();
    assert_eq!((out.domain, out.bus, out.slot), (0, 0x41, 0));

    let q = Nv0000CtrlGpuGetUuidFromGpuIdParams {
        gpu_id: vid,
        ..Default::default()
    };
    let out = rig
        .control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
            &q.to_bytes(),
        )
        .ok();
    let out = Nv0000CtrlGpuGetUuidFromGpuIdParams::from_bytes(&out).unwrap();
    assert!(out.gpu_uuid.starts_with(&uuid_string(&GUEST)));

    // GET_UUID_INFO takes the guest UUID; the host's names nothing.
    let by_uuid = |uuid: &[u8; 16]| {
        let mut q = Nv0000CtrlGpuGetUuidInfoParams::default();
        let s = uuid_string(uuid);
        q.gpu_uuid[..s.len()].copy_from_slice(&s);
        rig.control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_UUID_INFO,
            &q.to_bytes(),
        )
    };
    let out = Nv0000CtrlGpuGetUuidInfoParams::from_bytes(&by_uuid(&GUEST).ok()).unwrap();
    assert_eq!(out.gpu_id, vid);
    assert!(out.gpu_uuid.starts_with(&uuid_string(&GUEST)));
    let before = rig.dispatched();
    let r = by_uuid(&ASSIGNED.uuid);
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_OBJECT_NOT_FOUND));
    assert_eq!(rig.dispatched(), before);

    // GID_INFO in both forms; an answer without the host UUID is refused.
    type G = Nv2080CtrlGpuGetGidInfoParams;
    let data = offset_of!(G, data);
    for (form, guest) in [
        (ASSIGNED.uuid.to_vec(), GUEST.to_vec()),
        (uuid_string(&ASSIGNED.uuid), uuid_string(&GUEST)),
        (b"something else".to_vec(), Vec::new()),
    ] {
        rig.hook(move |req, buf| {
            ((req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL).then(|| {
                buf[NESTED + data..NESTED + data + form.len()].copy_from_slice(&form);
                0
            })
        });
        let r = rig.control(
            client,
            0x5D,
            c::NV2080_CTRL_CMD_GPU_GET_GID_INFO,
            &[0; G::SIZE],
        );
        if guest.is_empty() {
            assert_eq!(r.out.status, c::NV_ERR_NOT_SUPPORTED);
            assert!(r.params.iter().all(|&b| b == 0));
        } else {
            assert_eq!(&r.ok()[data..data + guest.len()], guest);
        }
    }
}

#[test]
fn subdevice_gpu_id_is_virtual_and_disable_channels_takes_no_event_pointer() {
    use rvisor_warden_gpu::abi::structs::{
        Nv2080CtrlFifoDisableChannelsParams, Nv2080CtrlGpuGetIdParams,
    };
    let rig = Rig::new();
    let client = rig.client();
    rig.hook(|req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
            && u32::from_le_bytes(buf[8..12].try_into().unwrap()) == c::NV2080_CTRL_CMD_GPU_GET_ID)
            .then(|| {
                buf[NESTED..NESTED + 4].copy_from_slice(&ASSIGNED.gpu_id.to_le_bytes());
                0
            })
    });
    let out = rig
        .control(
            client,
            0x5D,
            c::NV2080_CTRL_CMD_GPU_GET_ID,
            &[0; Nv2080CtrlGpuGetIdParams::SIZE],
        )
        .ok();
    assert_eq!(out, rig.virtual_gpu_id().to_le_bytes());

    type F = Nv2080CtrlFifoDisableChannelsParams;
    let mut q = F::default();
    rig.control(
        client,
        0x5D,
        c::NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS,
        &q.to_bytes(),
    )
    .ok();
    q.p_runlist_preempt_event = NvP64(C);
    let before = rig.dispatched();
    let r = rig.control(
        client,
        0x5D,
        c::NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS,
        &q.to_bytes(),
    );
    assert!(r.ret.is_err());
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn the_denial_counter_keeps_a_bounded_number_of_distinct_calls() {
    use rvisor_warden_gpu::nvidia::MAX_DENIED_KINDS;
    let rig = Rig::new();
    let client = rig.client();
    let n = MAX_DENIED_KINDS as u32 + 50;
    for i in 0..n {
        let r = rig.control(client, client, 0x2080_7000 + i, &[]);
        assert_eq!(r.out.status, c::NV_ERR_NOT_SUPPORTED);
    }
    let denied = rig.proxy.denied_calls();
    assert_eq!(denied.len(), MAX_DENIED_KINDS + 1);
    assert_eq!(denied.iter().map(|&(_, k)| k).sum::<u64>(), u64::from(n));
    assert!(denied.contains(&(DeniedCall::Other, 50)));
}

#[test]
fn bus_info_hides_the_interrupt_line_and_shows_the_guest_pci_location() {
    use rvisor_warden_gpu::abi::structs::{
        Nv2080CtrlBusGetInfoParams, Nv2080CtrlBusGetInfoV2Params,
    };
    use rvisor_warden_gpu::nvidia::PciLocation;
    use rvisor_warden_gpu::passthrough::CapabilityMask;
    let indices = [
        c::NV2080_CTRL_BUS_INFO_INDEX_INTLINE,
        c::NV2080_CTRL_BUS_INFO_INDEX_BUS_NUMBER,
        c::NV2080_CTRL_BUS_INFO_INDEX_DEVICE_NUMBER,
        c::NV2080_CTRL_BUS_INFO_INDEX_DOMAIN_NUMBER,
        0x3, // any other index keeps the driver's answer
    ];
    let entries: Vec<u8> = indices
        .iter()
        .flat_map(|&i| [i, 0])
        .flat_map(u32::to_le_bytes)
        .collect();
    let answered = |buf: &[u8]| -> Vec<u32> {
        buf.as_chunks::<4>()
            .0
            .iter()
            .skip(1)
            .step_by(2)
            .map(|b| u32::from_le_bytes(*b))
            .collect()
    };
    for (pci, want) in [
        (None, [0, 0x77, 0x77, 0x77, 0x77]),
        (
            Some(PciLocation {
                domain: 2,
                bus: 0x41,
                slot: 0,
                function: 0,
            }),
            [0, 0x41, 0, 2, 0x77],
        ),
    ] {
        let rig = Rig::configured(
            CapabilityMask::DEFAULT_COMPUTE,
            real_rm::DRIVER_VERSION,
            |g| {
                g.guest_pci = pci;
            },
        );
        let client = rig.client();
        rig.proxy.with_object_tree_mut(|t| {
            t.alloc_object(
                RmClientHandle(client),
                RmObjectHandle(client),
                RmObjectHandle(0x5D),
                RmObjectKind::SubDevice {
                    virtual_gpu_index: 0,
                },
            )
            .unwrap();
        });
        // The driver answers 0x77 for every index, in both layouts.
        rig.hook(|req, buf| {
            if (req & 0xFF) as u32 != c::NV_ESC_RM_CONTROL {
                return None;
            }
            let params = u64_at(buf, offset_of!(Nvos54Parameters, params)) - ARENA_BASE;
            let cmd = u32::from_le_bytes(buf[8..12].try_into().unwrap());
            let at = if cmd == c::NV2080_CTRL_CMD_BUS_GET_INFO {
                let list = offset_of!(Nv2080CtrlBusGetInfoParams, bus_info_list);
                let at = params as usize + list;
                (u64_at(buf, at) - ARENA_BASE) as usize
            } else {
                params as usize + offset_of!(Nv2080CtrlBusGetInfoV2Params, bus_info_list)
            };
            for e in 0..5 {
                buf[at + 8 * e + 4..at + 8 * e + 8].copy_from_slice(&0x77u32.to_le_bytes());
            }
            Some(0)
        });
        rig.put(C, &entries);
        let q = Nv2080CtrlBusGetInfoParams {
            bus_info_list_size: 5,
            bus_info_list: NvP64(C),
        };
        rig.control(client, 0x5D, c::NV2080_CTRL_CMD_BUS_GET_INFO, &q.to_bytes())
            .ok();
        assert_eq!(answered(&rig.get(C, entries.len())), want, "{pci:?}");

        let mut v2 = vec![0u8; Nv2080CtrlBusGetInfoV2Params::SIZE];
        v2[..4].copy_from_slice(&5u32.to_le_bytes());
        let list = offset_of!(Nv2080CtrlBusGetInfoV2Params, bus_info_list);
        v2[list..list + entries.len()].copy_from_slice(&entries);
        let out = rig
            .control(client, 0x5D, c::NV2080_CTRL_CMD_BUS_GET_INFO_V2, &v2)
            .ok();
        assert_eq!(
            answered(&out[list..list + entries.len()]),
            want,
            "V2 {pci:?}"
        );
    }
}

#[test]
fn finn_serialized_blocks_are_refused_before_the_driver() {
    use rvisor_warden_gpu::abi::NvHandle;
    use rvisor_warden_gpu::abi::structs::Nvos64Parameters;
    let rig = Rig::new();
    let client = rig.client();
    let before = rig.dispatched();
    let p = Nvos54Parameters {
        h_client: NvHandle(client),
        h_object: NvHandle(client),
        cmd: c::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,
        flags: c::NVOS54_FLAGS_FINN_SERIALIZED,
        params: NvP64(B),
        params_size: 4,
        status: 0,
    };
    rig.put(real_rm::A, &p.to_bytes());
    let req = real_rm::nv_iowr(c::NV_ESC_RM_CONTROL, 32);
    assert_eq!(rig.ioctl(&rig.ctl, req, 32), Ok(0));
    let out = Nvos54Parameters::from_bytes(&rig.get(real_rm::A, 32)).unwrap();
    assert_eq!(out.status, c::NV_ERR_INVALID_ARGUMENT);

    let a = Nvos64Parameters {
        h_root: NvHandle(client),
        h_object_parent: NvHandle(client),
        h_object_new: NvHandle(0xCC00),
        h_class: c::NV_CONFIDENTIAL_COMPUTE.raw(),
        p_alloc_parms: NvP64(B),
        params_size: 0x10_0000,
        flags: c::NVOS64_FLAGS_FINN_SERIALIZED,
        ..Default::default()
    };
    rig.put(real_rm::A, &a.to_bytes());
    let req = real_rm::nv_iowr(c::NV_ESC_RM_ALLOC, 48);
    assert_eq!(rig.ioctl(&rig.ctl, req, 48), Ok(0));
    let out = Nvos64Parameters::from_bytes(&rig.get(real_rm::A, 48)).unwrap();
    assert_eq!(out.status, c::NV_ERR_INVALID_ARGUMENT);
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn gsp_controls_are_capped_at_one_mebibyte() {
    use rvisor_warden_gpu::abi::NvHandle;
    let rig = Rig::new();
    let client = rig.client();
    let before = rig.dispatched();
    let p = Nvos54Parameters {
        h_client: NvHandle(client),
        h_object: NvHandle(0x5D),
        cmd: 0x2080_8159,
        flags: 0,
        params: NvP64(B),
        params_size: (1 << 20) + 1,
        status: 0,
    };
    // Guest memory large enough that only the cap stands between the block and the driver.
    let mem = rvisor_warden_gpu::passthrough::AtomicGuestMemory::new(real_rm::MEM_BASE, 3 << 20);
    use rvisor_warden_gpu::passthrough::GuestMemory;
    mem.write_bytes(real_rm::A, &p.to_bytes()).unwrap();
    let req = real_rm::nv_iowr(c::NV_ESC_RM_CONTROL, 32);
    let r = rig.proxy.ioctl(
        rvisor_warden_gpu::nvidia::IoctlCaller::Guest,
        rig.ctl.guest_fd,
        req,
        real_rm::A,
        32,
        &mem,
    );
    assert!(r.is_err(), "{r:?}");
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn a_list_beyond_the_parameter_cap_never_reaches_the_driver() {
    let rig = Rig::new();
    let client = rig.client();
    let before = rig.dispatched();
    let q = Nv2080CtrlGrGetInfoParams {
        gr_info_list_size: (1 << 20) / 8 + 1,
        gr_info_list: NvP64(C),
        ..Default::default()
    };
    let r = rig.control(client, 0x5D, c::NV2080_CTRL_CMD_GR_GET_INFO, &q.to_bytes());
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_INVALID_ARGUMENT));
    assert_eq!(rig.dispatched(), before);
}

/// A driver status leaves the guest's parameters and buffers as the guest wrote them.
#[test]
fn nothing_is_copied_out_unless_the_driver_answers_nv_ok() {
    let rig = Rig::new();
    let client = rig.client();
    rig.hook(|req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL).then(|| {
            buf.iter_mut().skip(64).for_each(|b| *b = 0xEE);
            let status = offset_of!(Nvos54Parameters, status);
            buf[status..status + 4].copy_from_slice(&0x1Fu32.to_le_bytes());
            0
        })
    });
    // A list control, a nested one, and the build version's string buffers.
    rig.put(C, &[0x11; 24]);
    let q = Nv2080CtrlGrGetInfoParams {
        gr_info_list_size: 3,
        gr_info_list: NvP64(C),
        ..Default::default()
    };
    let r = rig.control(client, 0x5D, c::NV2080_CTRL_CMD_GR_GET_INFO, &q.to_bytes());
    assert_eq!(r.out.status, 0x1F);
    assert_eq!(r.params, q.to_bytes());
    assert_eq!(rig.get(C, 24), [0x11; 24]);

    let q = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id: rig.virtual_gpu_id(),
        ..Default::default()
    };
    let r = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        &q.to_bytes(),
    );
    assert_eq!((r.out.status, r.params), (0x1F, q.to_bytes().to_vec()));

    type P = Nv0000CtrlSystemGetBuildVersionParams;
    let q = P {
        size_of_strings: 16,
        p_driver_version_buffer: NvP64(C),
        p_version_buffer: NvP64(C + 0x100),
        p_title_buffer: NvP64(C + 0x200),
        ..Default::default()
    };
    rig.put(C, &[0x11; 16]);
    let r = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION,
        &q.to_bytes(),
    );
    assert_eq!((r.out.status, r.params), (0x1F, q.to_bytes().to_vec()));
    assert_eq!(rig.get(C, 16), [0x11; 16]);
}

#[test]
fn embedded_client_handles_must_be_this_guests() {
    use rvisor_warden_gpu::abi::NvHandle;
    use rvisor_warden_gpu::abi::structs::{
        Nv83deAllocParameters, Nv2080CtrlFifoDisableChannelsParams,
    };
    let rig = Rig::new();
    let client = rig.client();
    type F = Nv2080CtrlFifoDisableChannelsParams;
    let mut q = F {
        num_channels: 1,
        ..Default::default()
    };
    q.h_client_list[0] = NvHandle(0xBAD0);
    // Past numChannels the list is not read.
    q.h_client_list[1] = NvHandle(0xBAD1);
    let before = rig.dispatched();
    let r = rig.control(
        client,
        0x5D,
        c::NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS,
        &q.to_bytes(),
    );
    assert!(r.ret.is_err());
    assert_eq!(rig.dispatched(), before);
    q.h_client_list[0] = NvHandle(client);
    rig.control(
        client,
        0x5D,
        c::NV2080_CTRL_CMD_FIFO_DISABLE_CHANNELS,
        &q.to_bytes(),
    )
    .ok();

    rig.proxy.with_object_tree_mut(|t| {
        t.alloc_object(
            RmClientHandle(client),
            RmObjectHandle(client),
            RmObjectHandle(0xD0),
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
    });
    let dbg = |app: u32| {
        let p = Nv83deAllocParameters {
            h_app_client: NvHandle(app),
            ..Default::default()
        };
        rig.alloc(
            client,
            0xD0,
            0xDB,
            c::GT200_DEBUGGER.raw(),
            Some(&p.to_bytes()),
        )
    };
    let before = rig.dispatched();
    assert!(dbg(0xBAD0).ret.is_err());
    assert_eq!(rig.dispatched(), before);
    assert_eq!(dbg(client).handle(), 0xDB);
}

#[test]
fn a_control_names_one_of_this_guests_clients_and_the_fabric_uuid_is_hidden() {
    use rvisor_warden_gpu::abi::structs::Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV580 as F;
    let rig = Rig::new();
    let client = rig.client();
    let before = rig.dispatched();
    let r = rig.control(
        0xBAD0,
        0xBAD0,
        c::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,
        &[0; 4],
    );
    assert_eq!((r.ret, r.out.status), (Ok(0), c::NV_ERR_INVALID_CLIENT));
    assert_eq!(rig.dispatched(), before);

    let uuid = offset_of!(F, cluster_uuid);
    rig.hook(move |req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL).then(|| {
            buf[NESTED..NESTED + F::SIZE].fill(0x5A);
            0
        })
    });
    let out = rig
        .control(
            client,
            0x5D,
            c::NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO,
            &[0; F::SIZE],
        )
        .ok();
    assert!(out[uuid..uuid + 16].iter().all(|&b| b == 0));
    assert_eq!(out[uuid + 16], 0x5A);
}
