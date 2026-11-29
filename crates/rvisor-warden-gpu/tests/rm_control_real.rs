#![forbid(unsafe_code)]

//! Real-layout `NV_ESC_RM_CONTROL` enumeration, identity and pointer-bearing controls
//! against a driver stand-in that speaks the real layouts: the driver sees host ids and
//! broker pointers only, the guest sees its assigned GPU under virtual ids only.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::mem::offset_of;
use std::sync::atomic::Ordering;

use real_rm::{ARENA_BASE, ASSIGNED, B, C, HOST_GPUS, INVALID_ID, Rig, ids_of, u64_at};
use rvisor_warden_gpu::abi::NvP64;
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuAttachIdsParams, Nv0000CtrlGpuGetIdInfoParams, Nv0000CtrlGpuGetIdInfoV2Params,
    Nv0000CtrlGpuGetPciInfoParams, Nv0000CtrlGpuGetProbedIdsParamsV580,
    Nv0000CtrlGpuGetUuidFromGpuIdParams, Nv0000CtrlGpuGetUuidInfoParams,
    Nv0000CtrlSystemGetBuildVersionParams, Nv0080AllocParameters, Nvos54Parameters,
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

fn uuid_string(uuid: &[u8; 16]) -> Vec<u8> {
    let mut s = b"GPU-".to_vec();
    s.extend(uuid.iter().flat_map(|b| format!("{b:02x}").into_bytes()));
    s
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
