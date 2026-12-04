#![forbid(unsafe_code)]

//! Cross-branch NVIDIA ABI handler verification matrix across all supported
//! driver versions (`550.54.15`, `570.133.07`, `580.178.04`, `580.196.11`,
//! `595.112.13`, `615.78.08`, `615.71.09`, `620.70.10`).
//!
//! Exercises every drifted RM allocation class, RM control struct, UVM ioctl,
//! and Step 5 intentional denial through real `NvidiaProxy::with_driver_version_str`
//! instances so layout drift across driver branches is verified end-to-end without
//! waiting on hardware for every branch.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::mem::offset_of;

use real_rm::{
    A, ARENA_BASE, ASSIGNED, HOST_GPUS, INVALID_ID, Rig, ids_of, leaks_broker_address, nv_iowr,
};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuAsyncAttachIdParams, Nv0000CtrlGpuGetIdInfoV2Params,
    Nv0000CtrlGpuGetProbedIdsParams, Nv0000CtrlGpuGetProbedIdsParamsV580,
    Nv0000CtrlGpuQueryDrainStateParams, Nv0000CtrlGpuWaitAttachIdParams,
    Nv0000CtrlSystemGetP2pCapsMatrixParams, Nv0000CtrlSystemGetP2pCapsParams,
    Nv0080AllocParameters, Nv2080AllocParameters, Nv2080CtrlCmdGetGpuFabricProbeInfoParams,
    Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV580, Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV615,
    Nv2080CtrlCmdNvlinkGetNvlinkStatusParams, Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV570,
    Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV580, Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV595,
    Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV620, Nv2080CtrlNvlinkLinkMask,
    Nv2080CtrlNvlinkLinkMaskV620, NvChannelAllocParams, NvChannelAllocParamsV570,
    NvChannelAllocParamsV615, NvChannelGroupAllocationParameters,
    NvChannelGroupAllocationParametersV615, NvChannelGroupAllocationParametersV620,
    NvCtxshareAllocationParameters, NvCtxshareAllocationParametersV620, NvIoctlExportToDmaBufFd,
    NvIoctlExportToDmaBufFdV570, NvIoctlExportToDmaBufFdV580, NvVaspaceAllocationParameters,
    NvVaspaceAllocationParametersV580, Nvos54Parameters, UvmCreateRangeGroupParams, UvmFreeParams,
    UvmFreeParamsV595, UvmUnregisterChannelParams, UvmUnregisterChannelParamsV595,
};
use rvisor_warden_gpu::abi::{
    AbiProfile, ClassId, DriverAbi, DriverSupportStatus, DriverVersion, NvHandle, NvUuid,
};
use rvisor_warden_gpu::passthrough::{CapabilityMask, PassthroughError};

const ALL_BRANCHES: &[&str] = &[
    "550.54.15",
    "570.133.07",
    "580.178.04",
    "580.196.11",
    "595.112.13",
    "615.78.08",
    "615.71.09",
    "620.70.10",
];

const CMD_OFF: usize = offset_of!(Nvos54Parameters, cmd);
const STATUS_OFF: usize = offset_of!(Nvos54Parameters, status);

fn nested_off(block: &[u8]) -> usize {
    let p = Nvos54Parameters::from_bytes(block).unwrap();
    (p.params.0 - ARENA_BASE) as usize
}

fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn uvm_ioctl(rig: &Rig, cmd: u32, payload: &[u8]) -> Result<Vec<u8>, PassthroughError> {
    rig.put(A, payload);
    let ret = rig.ioctl(&rig.uvm, u64::from(cmd), payload.len())?;
    assert_eq!(ret, 0);
    Ok(rig.get(A, payload.len()))
}

#[test]
fn driver_580_178_04_resolves_supported_profile_and_reflects_pci_info_v2_drift() {
    let v178 = DriverVersion::parse("580.178.04").unwrap();
    let v196 = DriverVersion::parse("580.196.11").unwrap();
    let abi_178 = DriverAbi::for_version(v178, false).expect("580.178.04 must be Supported");
    let abi_196 = DriverAbi::for_version(v196, false).expect("580.196.11 must be Supported");

    assert_eq!(abi_178.version(), v178);
    assert_eq!(abi_178.status(), DriverSupportStatus::Supported);
    assert_eq!(abi_178.profile(), AbiProfile::R580Dot178);
    assert_eq!(abi_196.profile(), AbiProfile::R580);

    // Extracted drift between 580.178.04 and 580.196.11:
    // NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2 is absent in 580.178.04 and present (28 B Simple) in 580.196.11.
    assert!(
        abi_178
            .rm_control(c::NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2)
            .is_none()
    );
    let pci_v2_196 = abi_196
        .rm_control(c::NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2)
        .expect("580.196.11 must allow NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2");
    assert_eq!(pci_v2_196.max_payload, 28);

    // Verify end-to-end through NvidiaProxy on both R580 profiles.
    let rig_178 = Rig::with(CapabilityMask::DEFAULT_COMPUTE, "580.178.04");
    assert_eq!(rig_178.proxy.driver_abi(), Some(abi_178));
    let client_178 = rig_178.client();
    let dev_178 = 0x2001;
    let subdev_178 = 0x3001;
    assert_eq!(
        rig_178
            .alloc(
                client_178,
                client_178,
                dev_178,
                c::NV01_DEVICE_0.raw(),
                Some(
                    &Nv0080AllocParameters {
                        h_client_share: NvHandle(client_178),
                        ..Default::default()
                    }
                    .to_bytes()
                ),
            )
            .out
            .status,
        0
    );
    assert_eq!(
        rig_178
            .alloc(
                client_178,
                dev_178,
                subdev_178,
                c::NV20_SUBDEVICE_0.raw(),
                Some(&Nv2080AllocParameters::default().to_bytes()),
            )
            .out
            .status,
        0
    );
    let before_178 = rig_178.dispatched();
    let resp_178 = rig_178.control(
        client_178,
        subdev_178,
        c::NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2,
        &[0u8; 28],
    );
    assert_eq!(resp_178.ret, Ok(0));
    assert_eq!(
        resp_178.out.status,
        c::NV_ERR_NOT_SUPPORTED,
        "580.178.04 must deny NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2 with NV_ERR_NOT_SUPPORTED"
    );
    assert_eq!(
        rig_178.dispatched(),
        before_178,
        "580.178.04 must refuse NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2 before reaching the host driver"
    );

    let rig_196 = Rig::with(CapabilityMask::DEFAULT_COMPUTE, "580.196.11");
    assert_eq!(rig_196.proxy.driver_abi(), Some(abi_196));
    let client_196 = rig_196.client();
    let dev_196 = 0x2001;
    let subdev_196 = 0x3001;
    assert_eq!(
        rig_196
            .alloc(
                client_196,
                client_196,
                dev_196,
                c::NV01_DEVICE_0.raw(),
                Some(
                    &Nv0080AllocParameters {
                        h_client_share: NvHandle(client_196),
                        ..Default::default()
                    }
                    .to_bytes()
                ),
            )
            .out
            .status,
        0
    );
    assert_eq!(
        rig_196
            .alloc(
                client_196,
                dev_196,
                subdev_196,
                c::NV20_SUBDEVICE_0.raw(),
                Some(&Nv2080AllocParameters::default().to_bytes()),
            )
            .out
            .status,
        0
    );
    let before_196 = rig_196.dispatched();
    let resp_196 = rig_196.control(
        client_196,
        subdev_196,
        c::NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2,
        &[0u8; 28],
    );
    assert_eq!(resp_196.ret, Ok(0));
    assert_eq!(resp_196.out.status, 0);
    assert_eq!(
        rig_196.dispatched(),
        before_196 + 1,
        "580.196.11 must forward NV2080_CTRL_CMD_BUS_GET_PCI_INFO_V2 to the host driver"
    );
}

#[test]
fn driver_615_71_09_resolves_supported_r615_profile_and_builds_proxy() {
    let ver = DriverVersion::parse("615.71.09").unwrap();
    let abi = DriverAbi::for_version(ver, false).expect("615.71.09 must be Supported");
    assert_eq!(abi.version(), ver);
    assert_eq!(abi.status(), DriverSupportStatus::Supported);
    assert_eq!(abi.profile(), AbiProfile::R615);

    let rig = Rig::with(CapabilityMask::DEFAULT_COMPUTE, "615.71.09");
    assert_eq!(rig.proxy.driver_abi(), Some(abi));
}

#[test]
fn all_six_branches_resolve_exact_abi_and_run_probed_ids_and_gpu_id_controls() {
    assert_eq!(DriverAbi::supported_versions().len(), ALL_BRANCHES.len());

    for &ver in ALL_BRANCHES {
        let major = DriverVersion::parse(ver).unwrap().major;
        let rig = Rig::with(CapabilityMask::DEFAULT_COMPUTE, ver);
        let client = rig.client();
        let vgpu = rig.virtual_gpu_id();

        // 1. NV0000_CTRL_CMD_GPU_GET_PROBED_IDS: 256 B on R550/R570, 384 B (+gpuFlags) on R580+.
        if major < 580 {
            let expected = Nv0000CtrlGpuGetProbedIdsParams::SIZE;
            let excl_off = offset_of!(Nv0000CtrlGpuGetProbedIdsParams, excluded_gpu_ids);
            assert_eq!(expected, 256);
            rig.hook(move |req, block| {
                if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
                    && u32_at(block, CMD_OFF) == c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS
                {
                    let at = nested_off(block);
                    let nested = &mut block[at..at + expected];
                    for (i, g) in HOST_GPUS.iter().enumerate() {
                        put_u32(nested, i * 4, g.gpu_id);
                    }
                    for i in HOST_GPUS.len()..32 {
                        put_u32(nested, i * 4, INVALID_ID);
                    }
                    for i in 0..32 {
                        put_u32(nested, excl_off + i * 4, INVALID_ID);
                    }
                    put_u32(block, STATUS_OFF, 0);
                    return Some(0);
                }
                None
            });
            let resp = rig.control(
                client,
                client,
                c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
                &vec![0u8; expected],
            );
            assert_eq!(resp.ret, Ok(0));
            assert_eq!(resp.out.status, 0, "branch {ver} PROBED_IDS failed");
            assert_eq!(ids_of(&resp.params[..excl_off]), vec![vgpu]);
            assert!(!leaks_broker_address(&resp.params));
        } else {
            let expected = Nv0000CtrlGpuGetProbedIdsParamsV580::SIZE;
            let excl_off = offset_of!(Nv0000CtrlGpuGetProbedIdsParamsV580, excluded_gpu_ids);
            let flags_off = offset_of!(Nv0000CtrlGpuGetProbedIdsParamsV580, gpu_flags);
            assert_eq!(expected, 384);
            rig.hook(move |req, block| {
                if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
                    && u32_at(block, CMD_OFF) == c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS
                {
                    let at = nested_off(block);
                    let nested = &mut block[at..at + expected];
                    nested.fill(0);
                    for (i, g) in HOST_GPUS.iter().enumerate() {
                        put_u32(nested, i * 4, g.gpu_id);
                        put_u32(nested, flags_off + i * 4, 0x11u32 << i);
                    }
                    for i in HOST_GPUS.len()..32 {
                        put_u32(nested, i * 4, INVALID_ID);
                    }
                    for i in 0..32 {
                        put_u32(nested, excl_off + i * 4, INVALID_ID);
                    }
                    put_u32(block, STATUS_OFF, 0);
                    return Some(0);
                }
                None
            });
            let resp = rig.control(
                client,
                client,
                c::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
                &vec![0u8; expected],
            );
            assert_eq!(resp.ret, Ok(0));
            assert_eq!(resp.out.status, 0, "branch {ver} PROBED_IDS V580 failed");
            let parsed = Nv0000CtrlGpuGetProbedIdsParamsV580::from_bytes(&resp.params).unwrap();
            assert_eq!(parsed.gpu_ids[0], vgpu);
            assert_eq!(parsed.gpu_ids[1], INVALID_ID);
            // ASSIGNED is HOST_GPUS[1] -> flag 0x11 << 1 = 0x22 shifted to slot 0.
            assert_eq!(parsed.gpu_flags[0], 0x22);
            assert_eq!(parsed.gpu_flags[1], 0);
        }

        // 2. Single-GPU-ID controls: QUERY_DRAIN_STATE, ASYNC_ATTACH_ID, WAIT_ATTACH_ID.
        let drain_state_off = offset_of!(Nv0000CtrlGpuQueryDrainStateParams, drain_state);
        rig.hook(move |req, block| {
            if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL {
                let cmd = u32_at(block, CMD_OFF);
                if matches!(
                    cmd,
                    c::NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE
                        | c::NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID
                        | c::NV0000_CTRL_CMD_GPU_WAIT_ATTACH_ID
                ) {
                    let at = nested_off(block);
                    assert_eq!(
                        u32_at(block, at),
                        ASSIGNED.gpu_id,
                        "branch {ver} cmd {cmd:#x} must see translated host gpu_id"
                    );
                    if cmd == c::NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE {
                        put_u32(block, at + drain_state_off, 1);
                    }
                    put_u32(block, STATUS_OFF, 0);
                    return Some(0);
                }
            }
            None
        });

        let drain_in = Nv0000CtrlGpuQueryDrainStateParams {
            gpu_id: vgpu,
            drain_state: 0,
            flags: 0,
        };
        let drain_out = rig.control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE,
            &drain_in.to_bytes(),
        );
        assert_eq!(drain_out.ret, Ok(0));
        assert_eq!(drain_out.out.status, 0, "branch {ver} QUERY_DRAIN_STATE");
        let drain_parsed =
            Nv0000CtrlGpuQueryDrainStateParams::from_bytes(&drain_out.params).unwrap();
        assert_eq!(drain_parsed.gpu_id, vgpu);
        assert_eq!(drain_parsed.drain_state, 1);

        let async_in = Nv0000CtrlGpuAsyncAttachIdParams { gpu_id: vgpu };
        let async_out = rig.control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_ASYNC_ATTACH_ID,
            &async_in.to_bytes(),
        );
        assert_eq!(async_out.ret, Ok(0));
        assert_eq!(async_out.out.status, 0, "branch {ver} ASYNC_ATTACH_ID");
        assert_eq!(
            Nv0000CtrlGpuAsyncAttachIdParams::from_bytes(&async_out.params)
                .unwrap()
                .gpu_id,
            vgpu
        );

        let wait_in = Nv0000CtrlGpuWaitAttachIdParams { gpu_id: vgpu };
        let wait_out = rig.control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_WAIT_ATTACH_ID,
            &wait_in.to_bytes(),
        );
        assert_eq!(wait_out.ret, Ok(0));
        assert_eq!(wait_out.out.status, 0, "branch {ver} WAIT_ATTACH_ID");
        assert_eq!(
            Nv0000CtrlGpuWaitAttachIdParams::from_bytes(&wait_out.params)
                .unwrap()
                .gpu_id,
            vgpu
        );

        // Unassigned virtual GPU ID must be rejected before reaching the driver.
        let before = rig.dispatched();
        let bad = rig.control(
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_QUERY_DRAIN_STATE,
            &Nv0000CtrlGpuQueryDrainStateParams {
                gpu_id: vgpu + 9,
                drain_state: 0,
                flags: 0,
            }
            .to_bytes(),
        );
        assert_eq!(bad.ret, Ok(0));
        assert_eq!(bad.out.status, c::NV_ERR_INVALID_ARGUMENT);
        assert_eq!(rig.dispatched(), before);
    }
}

#[test]
fn all_six_branches_scrub_fabric_uuid_and_enforce_nvlink_status_sizes() {
    for &ver in ALL_BRANCHES {
        let major = DriverVersion::parse(ver).unwrap().major;
        let rig = Rig::with(CapabilityMask::DEFAULT_COMPUTE, ver);
        let client = rig.client();
        let dev = 0x2001;
        let sub = 0x3001;
        assert_eq!(
            rig.alloc(
                client,
                client,
                dev,
                c::NV01_DEVICE_0.raw(),
                Some(
                    &Nv0080AllocParameters {
                        h_client_share: NvHandle(client),
                        ..Default::default()
                    }
                    .to_bytes()
                ),
            )
            .out
            .status,
            0
        );
        assert_eq!(
            rig.alloc(
                client,
                dev,
                sub,
                c::NV20_SUBDEVICE_0.raw(),
                Some(&Nv2080AllocParameters::default().to_bytes()),
            )
            .out
            .status,
            0
        );

        // 1. NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO (48 B / 56 B / 320 B).
        let (fabric_size, uuid_off) = match major {
            550 | 570 => (
                Nv2080CtrlCmdGetGpuFabricProbeInfoParams::SIZE,
                offset_of!(Nv2080CtrlCmdGetGpuFabricProbeInfoParams, cluster_uuid),
            ),
            580 | 595 => (
                Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV580::SIZE,
                offset_of!(Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV580, cluster_uuid),
            ),
            _ => (
                Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV615::SIZE,
                offset_of!(Nv2080CtrlCmdGetGpuFabricProbeInfoParamsV615, cluster_uuid),
            ),
        };
        rig.hook(move |req, block| {
            if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
                && u32_at(block, CMD_OFF) == c::NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO
            {
                let at = nested_off(block);
                let nested = &mut block[at..at + fabric_size];
                nested[uuid_off..uuid_off + 16].fill(0xAB);
                put_u32(block, STATUS_OFF, 0);
                return Some(0);
            }
            None
        });
        let fabric_resp = rig.control(
            client,
            sub,
            c::NV2080_CTRL_CMD_GET_GPU_FABRIC_PROBE_INFO,
            &vec![0u8; fabric_size],
        );
        assert_eq!(fabric_resp.ret, Ok(0));
        assert_eq!(fabric_resp.out.status, 0, "branch {ver} FABRIC_PROBE_INFO");
        assert_eq!(
            &fabric_resp.params[uuid_off..uuid_off + 16],
            &[0u8; 16],
            "branch {ver} cluster_uuid must be zeroed"
        );

        // 2. NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS (5896 / 13320 / 13344 / 13864 / 27704 B).
        let (nvlink_size, wide_off) = match major {
            550 => (Nv2080CtrlCmdNvlinkGetNvlinkStatusParams::SIZE, None),
            570 => (Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV570::SIZE, None),
            580 => (
                Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV580::SIZE,
                Some(
                    offset_of!(Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV580, enabled_links)
                        + offset_of!(Nv2080CtrlNvlinkLinkMask, masks),
                ),
            ),
            595 | 615 => (
                Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV595::SIZE,
                Some(
                    offset_of!(Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV595, enabled_links)
                        + offset_of!(Nv2080CtrlNvlinkLinkMask, masks),
                ),
            ),
            _ => (
                Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV620::SIZE,
                Some(
                    offset_of!(Nv2080CtrlCmdNvlinkGetNvlinkStatusParamsV620, enabled_links)
                        + offset_of!(Nv2080CtrlNvlinkLinkMaskV620, masks),
                ),
            ),
        };

        // Zero links -> succeeds.
        rig.hook(move |req, block| {
            if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
                && u32_at(block, CMD_OFF) == c::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS
            {
                let at = nested_off(block);
                block[at..at + nvlink_size].fill(0);
                put_u32(block, STATUS_OFF, 0);
                return Some(0);
            }
            None
        });
        let zero_resp = rig.control(
            client,
            sub,
            c::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS,
            &vec![0u8; nvlink_size],
        );
        assert_eq!(zero_resp.ret, Ok(0));
        assert_eq!(zero_resp.out.status, 0, "branch {ver} NVLINK zero links");

        // Non-zero link bit (legacy mask on R550/R570, or wide mask on R580+) -> NOT_SUPPORTED.
        let legacy_mask_off =
            offset_of!(Nv2080CtrlCmdNvlinkGetNvlinkStatusParams, enabled_link_mask);
        rig.hook(move |req, block| {
            if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
                && u32_at(block, CMD_OFF) == c::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS
            {
                let at = nested_off(block);
                let nested = &mut block[at..at + nvlink_size];
                nested.fill(0);
                if let Some(off) = wide_off {
                    nested[off] = 1;
                } else {
                    put_u32(nested, legacy_mask_off, 1);
                }
                put_u32(block, STATUS_OFF, 0);
                return Some(0);
            }
            None
        });
        let live_resp = rig.control(
            client,
            sub,
            c::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_STATUS,
            &vec![0u8; nvlink_size],
        );
        assert_eq!(live_resp.ret, Ok(0));
        assert_eq!(
            live_resp.out.status,
            c::NV_ERR_NOT_SUPPORTED,
            "branch {ver} NVLINK with active link must answer NV_ERR_NOT_SUPPORTED"
        );
    }
}

#[test]
fn all_six_branches_handle_drifted_rm_alloc_and_uvm_layouts() {
    for &ver in ALL_BRANCHES {
        let major = DriverVersion::parse(ver).unwrap().major;
        let rig = Rig::with(CapabilityMask::DEFAULT_COMPUTE, ver);
        let client = rig.client();
        let dev = 0x2001;
        let vas = 0x4001;
        let grp = 0x4002;
        let ctx = 0x4003;
        let ch = 0x4004;

        assert_eq!(
            rig.alloc(
                client,
                client,
                dev,
                c::NV01_DEVICE_0.raw(),
                Some(
                    &Nv0080AllocParameters {
                        h_client_share: NvHandle(client),
                        ..Default::default()
                    }
                    .to_bytes()
                ),
            )
            .out
            .status,
            0
        );

        // FERMI_VASPACE_A: 48 B on R550/R570 vs 56 B on R580+.
        let vas_bytes = if major < 580 {
            NvVaspaceAllocationParameters::default().to_bytes().to_vec()
        } else {
            NvVaspaceAllocationParametersV580::default()
                .to_bytes()
                .to_vec()
        };
        assert_eq!(
            rig.alloc(client, dev, vas, c::FERMI_VASPACE_A.raw(), Some(&vas_bytes))
                .out
                .status,
            0,
            "branch {ver} FERMI_VASPACE_A"
        );

        // KEPLER_CHANNEL_GROUP_A: 20 B (R550..R595), 28 B (R615), 32 B (R620).
        let grp_bytes = match major {
            550..=595 => NvChannelGroupAllocationParameters {
                h_va_space: NvHandle(vas),
                ..Default::default()
            }
            .to_bytes()
            .to_vec(),
            615 => NvChannelGroupAllocationParametersV615 {
                h_va_space: NvHandle(vas),
                ..Default::default()
            }
            .to_bytes()
            .to_vec(),
            _ => NvChannelGroupAllocationParametersV620 {
                h_va_space: NvHandle(vas),
                ..Default::default()
            }
            .to_bytes()
            .to_vec(),
        };
        assert_eq!(
            rig.alloc(
                client,
                dev,
                grp,
                c::KEPLER_CHANNEL_GROUP_A.raw(),
                Some(&grp_bytes)
            )
            .out
            .status,
            0,
            "branch {ver} KEPLER_CHANNEL_GROUP_A"
        );

        // FERMI_CONTEXT_SHARE_A: 12 B (R550..R615) vs 16 B (R620).
        let ctx_bytes = if major < 620 {
            NvCtxshareAllocationParameters {
                h_va_space: NvHandle(vas),
                ..Default::default()
            }
            .to_bytes()
            .to_vec()
        } else {
            NvCtxshareAllocationParametersV620 {
                h_va_space: NvHandle(vas),
                ..Default::default()
            }
            .to_bytes()
            .to_vec()
        };
        assert_eq!(
            rig.alloc(
                client,
                grp,
                ctx,
                c::FERMI_CONTEXT_SHARE_A.raw(),
                Some(&ctx_bytes)
            )
            .out
            .status,
            0,
            "branch {ver} FERMI_CONTEXT_SHARE_A"
        );

        // AMPERE_CHANNEL_GPFIFO_A: 360 B (R550), 368 B (R570..R595), 376 B (R615..R620).
        let ch_bytes = match major {
            550 => NvChannelAllocParams {
                h_va_space: NvHandle(vas),
                h_context_share: NvHandle(ctx),
                ..Default::default()
            }
            .to_bytes()
            .to_vec(),
            570..=595 => NvChannelAllocParamsV570 {
                h_va_space: NvHandle(vas),
                h_context_share: NvHandle(ctx),
                ..Default::default()
            }
            .to_bytes()
            .to_vec(),
            _ => NvChannelAllocParamsV615 {
                h_va_space: NvHandle(vas),
                h_context_share: NvHandle(ctx),
                ..Default::default()
            }
            .to_bytes()
            .to_vec(),
        };
        assert_eq!(
            rig.alloc(
                client,
                grp,
                ch,
                c::AMPERE_CHANNEL_GPFIFO_A.raw(),
                Some(&ch_bytes)
            )
            .out
            .status,
            0,
            "branch {ver} AMPERE_CHANNEL_GPFIFO_A"
        );

        // BLACKWELL_CHANNEL_GPFIFO_A: absent on R550 (refused), allowed on R570..R620.
        let bw = rig.alloc(
            client,
            grp,
            0x4005,
            c::BLACKWELL_CHANNEL_GPFIFO_A.raw(),
            Some(&ch_bytes),
        );
        if major == 550 {
            assert_eq!(
                bw.out.status,
                c::NV_ERR_INVALID_CLASS,
                "R550 must refuse BLACKWELL_CHANNEL_GPFIFO_A"
            );
        } else {
            assert_eq!(
                bw.out.status, 0,
                "branch {ver} must accept BLACKWELL_CHANNEL_GPFIFO_A"
            );
        }

        // UVM_UNREGISTER_CHANNEL: 28 B UUID-checked on R550..R580 vs 12 B Simple on R595+.
        if major < 595 {
            let good = UvmUnregisterChannelParams {
                gpu_uuid: NvUuid {
                    uuid: ASSIGNED.uuid,
                },
                h_client: NvHandle(client),
                h_channel: NvHandle(ch),
                rm_status: 0,
            };
            uvm_ioctl(&rig, c::UVM_UNREGISTER_CHANNEL, &good.to_bytes())
                .expect("assigned UUID accepted");

            // `uvm_api_unregister_channel` on R550..R580 ignores `gpuUuid`, and `libcuda` leaves
            // it zeroed when tearing down channels during `cuCheckpointProcessCheckpoint`.
            let zero_uuid = UvmUnregisterChannelParams {
                gpu_uuid: NvUuid::default(),
                h_client: NvHandle(client),
                h_channel: NvHandle(ch),
                rm_status: 0,
            };
            uvm_ioctl(&rig, c::UVM_UNREGISTER_CHANNEL, &zero_uuid.to_bytes())
                .expect("zeroed gpuUuid accepted for R550..R580 UVM_UNREGISTER_CHANNEL");
            assert_eq!(
                &rig.last_seen().block[..16],
                &[0u8; 16],
                "branch {ver} must forward zeroed gpuUuid unchanged on UVM_UNREGISTER_CHANNEL"
            );
            assert_eq!(
                &rig.get(A, UvmUnregisterChannelParams::SIZE)[..16],
                &[0u8; 16],
                "branch {ver} must preserve zeroed gpuUuid on copy-out for UVM_UNREGISTER_CHANNEL"
            );

            let bad = UvmUnregisterChannelParams {
                gpu_uuid: NvUuid {
                    uuid: HOST_GPUS[0].uuid,
                },
                h_client: NvHandle(client),
                h_channel: NvHandle(ch),
                rm_status: 0,
            };
            assert!(
                matches!(
                    uvm_ioctl(&rig, c::UVM_UNREGISTER_CHANNEL, &bad.to_bytes()),
                    Err(PassthroughError::DeviceNotAssigned(_))
                ),
                "branch {ver} must reject unassigned UUID in UVM_UNREGISTER_CHANNEL"
            );
        } else {
            let simple = UvmUnregisterChannelParamsV595 {
                h_client: NvHandle(client),
                h_channel: NvHandle(ch),
                rm_status: 0,
            };
            uvm_ioctl(&rig, c::UVM_UNREGISTER_CHANNEL, &simple.to_bytes())
                .expect("R595+ Simple UVM_UNREGISTER_CHANNEL accepted");
        }

        // UVM_FREE: 24 B on R550..R580 vs 16 B on R595+.
        let free_bytes = if major < 595 {
            UvmFreeParams::default().to_bytes().to_vec()
        } else {
            UvmFreeParamsV595::default().to_bytes().to_vec()
        };
        uvm_ioctl(&rig, c::UVM_FREE, &free_bytes).expect("UVM_FREE accepted");

        // UVM_CREATE_RANGE_GROUP: present on R550..R595, removed on R615+.
        let rg_res = uvm_ioctl(
            &rig,
            c::UVM_CREATE_RANGE_GROUP,
            &UvmCreateRangeGroupParams::default().to_bytes(),
        );
        if major < 615 {
            rg_res.expect("branch < 615 supports UVM_CREATE_RANGE_GROUP");
        } else {
            assert!(
                matches!(rg_res, Err(PassthroughError::IoctlDenied { .. })),
                "branch {ver} must deny removed UVM_CREATE_RANGE_GROUP"
            );
        }
    }
}

#[test]
fn p2p_caps_and_matrix_scrub_unused_gpu_ids_tail_to_invalid_id_before_driver() {
    let rig = Rig::new();
    let client = rig.client();
    let vgpu = rig.virtual_gpu_id();

    // 1. NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS
    let mut params = Nv0000CtrlSystemGetP2pCapsParams {
        gpu_count: 1,
        ..Default::default()
    };
    params.gpu_ids[0] = vgpu;
    // Plant arbitrary guest garbage in the unused tail slots 1..32.
    for slot in &mut params.gpu_ids[1..] {
        *slot = 0xDEAD_BEEF;
    }

    rig.hook(|req, block| {
        if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
            && u32_at(block, CMD_OFF) == c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS
        {
            let at = nested_off(block);
            let nested = &block[at..at + Nv0000CtrlSystemGetP2pCapsParams::SIZE];
            let seen = Nv0000CtrlSystemGetP2pCapsParams::from_bytes(nested).unwrap();
            assert_eq!(seen.gpu_ids[0], ASSIGNED.gpu_id);
            for &tail in &seen.gpu_ids[1..] {
                assert_eq!(
                    tail,
                    c::NV0000_CTRL_GPU_INVALID_ID,
                    "unused gpu_ids tail must be scrubbed before driver"
                );
            }
            put_u32(block, STATUS_OFF, 0);
            return Some(0);
        }
        None
    });

    let resp = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS,
        &params.to_bytes(),
    );
    assert_eq!(resp.ret, Ok(0));
    assert_eq!(resp.out.status, 0);
    let out = Nv0000CtrlSystemGetP2pCapsParams::from_bytes(&resp.params).unwrap();
    assert_eq!(out.gpu_ids[0], vgpu);
    assert_eq!(out.gpu_ids[1], 0xDEAD_BEEF);

    // 2. NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX
    let mut matrix = Nv0000CtrlSystemGetP2pCapsMatrixParams {
        grp_a_count: 1,
        grp_b_count: 1,
        ..Default::default()
    };
    matrix.gpu_id_grp_a[0] = vgpu;
    matrix.gpu_id_grp_b[0] = vgpu;
    for slot in &mut matrix.gpu_id_grp_a[1..] {
        *slot = 0xCAFE_BABE;
    }
    for slot in &mut matrix.gpu_id_grp_b[1..] {
        *slot = 0xFEED_FACE;
    }

    rig.hook(|req, block| {
        if (req & 0xFF) as u32 == c::NV_ESC_RM_CONTROL
            && u32_at(block, CMD_OFF) == c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX
        {
            let at = nested_off(block);
            let nested = &block[at..at + Nv0000CtrlSystemGetP2pCapsMatrixParams::SIZE];
            let seen = Nv0000CtrlSystemGetP2pCapsMatrixParams::from_bytes(nested).unwrap();
            assert_eq!(seen.gpu_id_grp_a[0], ASSIGNED.gpu_id);
            assert_eq!(seen.gpu_id_grp_b[0], ASSIGNED.gpu_id);
            for &tail in seen.gpu_id_grp_a[1..]
                .iter()
                .chain(seen.gpu_id_grp_b[1..].iter())
            {
                assert_eq!(
                    tail,
                    c::NV0000_CTRL_GPU_INVALID_ID,
                    "unused p2p matrix tail must be scrubbed before driver"
                );
            }
            put_u32(block, STATUS_OFF, 0);
            return Some(0);
        }
        None
    });

    let mresp = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_MATRIX,
        &matrix.to_bytes(),
    );
    assert_eq!(mresp.ret, Ok(0));
    assert_eq!(mresp.out.status, 0);
    let mout = Nv0000CtrlSystemGetP2pCapsMatrixParams::from_bytes(&mresp.params).unwrap();
    assert_eq!(mout.gpu_id_grp_a[0], vgpu);
    assert_eq!(mout.gpu_id_grp_a[1], 0xCAFE_BABE);
    assert_eq!(mout.gpu_id_grp_b[1], 0xFEED_FACE);
}

#[test]
fn all_six_branches_refuse_intentional_step5_isolation_denials_before_driver() {
    for &ver in ALL_BRANCHES {
        let dv = DriverVersion::parse(ver).unwrap();
        let major = dv.major;
        let abi = DriverAbi::for_version(dv, false).unwrap();
        let rig = Rig::with(CapabilityMask::DEFAULT_COMPUTE, ver);
        let client = rig.client();
        let dev = 0x2001;
        let sub = 0x3001;
        alloc_device_and_subdevice(&rig, client, dev, sub);

        let before = rig.dispatched();

        // 1. NV_ESC_NUMA_INFO: host CPU/NUMA topology must never reach the driver.
        rig.put(A, &[0u8; 64]);
        let numa_err = rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_NUMA_INFO, 64), 64);
        assert!(
            matches!(numa_err, Err(PassthroughError::ValidationFailed(_))),
            "branch {ver} NV_ESC_NUMA_INFO must fail closed: {numa_err:?}"
        );

        // 2. NV_ESC_EXPORT_TO_DMABUF_FD: host dma-buf fd export is refused before driver.
        let dmabuf_size = match major {
            550 => NvIoctlExportToDmaBufFd::SIZE,
            570 => NvIoctlExportToDmaBufFdV570::SIZE,
            _ => NvIoctlExportToDmaBufFdV580::SIZE,
        };
        rig.put(A, &vec![0u8; dmabuf_size]);
        let dmabuf_err = rig.ioctl(
            &rig.ctl,
            nv_iowr(c::NV_ESC_EXPORT_TO_DMABUF_FD, dmabuf_size),
            dmabuf_size,
        );
        assert!(
            matches!(dmabuf_err, Err(PassthroughError::IoctlDenied { .. })),
            "branch {ver} NV_ESC_EXPORT_TO_DMABUF_FD must be denied under DEFAULT_COMPUTE: {dmabuf_err:?}"
        );

        // 3. NV_ESC_RM_SHARE: cross-client object sharing is refused before driver.
        let share_size = abi.frontend_ioctl(c::NV_ESC_RM_SHARE).unwrap().max_payload as usize;
        rig.put(A, &vec![0u8; share_size]);
        let share_err = rig.ioctl(
            &rig.ctl,
            nv_iowr(c::NV_ESC_RM_SHARE, share_size),
            share_size,
        );
        assert!(
            matches!(share_err, Err(PassthroughError::IoctlDenied { .. })),
            "branch {ver} NV_ESC_RM_SHARE must be denied: {share_err:?}"
        );

        // 4. Intentionally refused RM controls (host PIDs, sibling MIG partitions,
        //    untranslated topology, host memacct limits) must answer NV_ERR_NOT_SUPPORTED.
        let mut denied_controls: Vec<(u32, u32)> = vec![
            (sub, c::NV2080_CTRL_CMD_GPU_GET_PIDS),
            (sub, c::NV2080_CTRL_CMD_GPU_GET_PID_INFO),
            (sub, c::NV2080_CTRL_CMD_GPU_GET_PARTITIONS),
            (sub, c::NV2080_CTRL_CMD_GPU_DESCRIBE_PARTITIONS),
            (sub, c::NV2080_CTRL_CMD_GPU_GET_ACTIVE_PARTITION_IDS),
            (sub, c::NV2080_CTRL_CMD_GPU_GET_PARTITION_CAPACITY),
            (client, c::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_V2),
            (client, c::NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS),
            (client, c::NV00FD_CTRL_CMD_ATTACH_GPU),
            (client, c::NV_CONF_COMPUTE_CTRL_CMD_SYSTEM_GET_GPUS_STATE),
        ];
        if major >= 615 {
            denied_controls.push((client, c::NV0000_CTRL_OS_UNIX_CMD_MEMACCT_GET_LIMITS));
        }
        for (obj, cmd) in denied_controls {
            let size = abi.rm_control(cmd).unwrap().max_payload as usize;
            let resp = rig.control(client, obj, cmd, &vec![0u8; size]);
            assert_eq!(resp.ret, Ok(0), "branch {ver} cmd {cmd:#x}");
            assert_eq!(
                resp.out.status,
                c::NV_ERR_NOT_SUPPORTED,
                "branch {ver} cmd {cmd:#x} must answer NV_ERR_NOT_SUPPORTED"
            );
        }

        // 5. Intentionally refused RM allocation classes (host event ring buffers,
        //    IMEX sessions, multicast fabric) must answer NV_ERR_INVALID_CLASS.
        for (idx, class) in [
            c::NV_EVENT_BUFFER,
            c::NV_IMEX_SESSION,
            c::NV_MEMORY_MULTICAST_FABRIC,
        ]
        .iter()
        .enumerate()
        {
            let size = abi.rm_alloc(*class).unwrap().max_payload as usize;
            let resp = rig.alloc(
                client,
                dev,
                0x5000 + idx as u32,
                class.raw(),
                Some(&vec![0u8; size]),
            );
            assert_eq!(resp.ret, Ok(0), "branch {ver} class {class}");
            assert_eq!(
                resp.out.status,
                c::NV_ERR_INVALID_CLASS,
                "branch {ver} class {class} must answer NV_ERR_INVALID_CLASS"
            );
        }

        assert_eq!(
            rig.dispatched(),
            before,
            "branch {ver}: no intentional Step 5 denial may reach the host driver"
        );

        // NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS requires GRAPHICS in DriverAbi;
        // verify the by-name refusal still rejects it when GRAPHICS is granted.
        let grig = Rig::with(
            CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::GRAPHICS),
            ver,
        );
        let gclient = grig.client();
        let gbefore = grig.dispatched();
        let gsync_size = abi
            .rm_control(c::NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS)
            .unwrap()
            .max_payload as usize;
        let gsync_resp = grig.control(
            gclient,
            gclient,
            c::NV0000_CTRL_CMD_GSYNC_GET_ATTACHED_IDS,
            &vec![0u8; gsync_size],
        );
        assert_eq!(gsync_resp.ret, Ok(0), "branch {ver} graphics GSYNC");
        assert_eq!(
            gsync_resp.out.status,
            c::NV_ERR_NOT_SUPPORTED,
            "branch {ver} GSYNC_GET_ATTACHED_IDS must stay refused with GRAPHICS"
        );
        assert_eq!(
            grig.dispatched(),
            gbefore,
            "branch {ver}: GSYNC_GET_ATTACHED_IDS must not reach the driver with GRAPHICS"
        );
    }
}

fn alloc_device_and_subdevice(rig: &Rig, client: u32, dev: u32, sub: u32) {
    let q = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id: rig.virtual_gpu_id(),
        ..Default::default()
    };
    let id_resp = rig.control(
        client,
        client,
        c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        &q.to_bytes(),
    );
    assert_eq!(id_resp.ret, Ok(0), "GET_ID_INFO_V2 failed");
    assert_eq!(id_resp.out.status, 0, "GET_ID_INFO_V2 status nonzero");

    let dev_resp = rig.alloc(
        client,
        client,
        dev,
        c::NV01_DEVICE_0.raw(),
        Some(
            &Nv0080AllocParameters {
                h_client_share: NvHandle(client),
                ..Default::default()
            }
            .to_bytes(),
        ),
    );
    assert_eq!(dev_resp.ret, Ok(0), "NV01_DEVICE_0 alloc failed");
    assert_eq!(dev_resp.out.status, 0, "NV01_DEVICE_0 status nonzero");

    let sub_resp = rig.alloc(
        client,
        dev,
        sub,
        c::NV20_SUBDEVICE_0.raw(),
        Some(&Nv2080AllocParameters::default().to_bytes()),
    );
    assert_eq!(sub_resp.ret, Ok(0), "NV20_SUBDEVICE_0 alloc failed");
    assert_eq!(sub_resp.out.status, 0, "NV20_SUBDEVICE_0 status nonzero");
}

#[test]
fn all_six_branches_refuse_r615_audit_named_denials() {
    for &ver in ALL_BRANCHES {
        let dv = DriverVersion::parse(ver).unwrap();
        let major = dv.major;
        let abi = DriverAbi::for_version(dv, false).unwrap();

        assert!(
            abi.rm_alloc(ClassId::new(c::AMPERE_SMC_MONITOR_SESSION))
                .is_none(),
            "branch {ver}: AMPERE_SMC_MONITOR_SESSION must stay out of DriverAbi tables"
        );

        // 1. Under DEFAULT_COMPUTE, all 15 calls from the 615.71.09 audit are denied before driver.
        let rig = Rig::with(CapabilityMask::DEFAULT_COMPUTE, ver);
        let client = rig.client();
        let dev = 0x2001;
        let sub = 0x3001;
        alloc_device_and_subdevice(&rig, client, dev, sub);

        let before = rig.dispatched();

        // Both RM_ALLOC classes denied with NV_ERR_INVALID_CLASS.
        for (idx, &(class, size)) in [
            (c::AMPERE_SMC_MONITOR_SESSION, 8usize),
            (c::NV04_DISPLAY_COMMON.raw(), 0usize),
        ]
        .iter()
        .enumerate()
        {
            let payload = vec![0u8; size];
            let resp = rig.alloc(
                client,
                dev,
                0x6000 + idx as u32,
                class,
                (size > 0).then_some(payload.as_slice()),
            );
            assert_eq!(resp.ret, Ok(0), "branch {ver} class {class:#x}");
            assert_eq!(
                resp.out.status,
                c::NV_ERR_INVALID_CLASS,
                "branch {ver} class {class:#x} must answer NV_ERR_INVALID_CLASS"
            );
        }

        // All 13 RM_CONTROL commands denied with NV_ERR_NOT_SUPPORTED.
        let mut controls: Vec<(u32, u32)> = vec![
            (client, c::NV0000_CTRL_CMD_GPUACCT_GET_ACCOUNTING_STATE),
            (sub, c::NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS),
            (sub, c::NV90E7_CTRL_CMD_BBX_GET_LAST_FLUSH_TIME),
            (sub, c::NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS),
            (sub, c::NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS),
            (sub, c::NV2080_CTRL_CMD_BUS_GET_PCIE_REQ_ATOMICS_CAPS),
            (sub, c::NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_STATS),
            (sub, c::NV2080_CTRL_GPU_GET_NVFBC_SW_SESSION_STATS),
            (sub, c::NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES),
        ];
        if major >= 570 {
            controls.push((sub, c::NV2080_CTRL_CMD_NVLINK_GET_PLATFORM_INFO));
            controls.push((sub, c::NV2080_CTRL_CMD_BUS_GET_PCIE_CPL_ATOMICS_CAPS));
        }
        if major >= 580 {
            controls.push((sub, c::NV2080_CTRL_CMD_ECC_GET_REPAIR_STATUS));
        }
        if major >= 595 {
            controls.push((sub, c::NV90E7_CTRL_CMD_BBX_GET_TIME_DATA));
        }
        for &(obj, cmd) in &controls {
            let size = abi.rm_control(cmd).unwrap().max_payload as usize;
            let resp = rig.control(client, obj, cmd, &vec![0u8; size]);
            assert_eq!(resp.ret, Ok(0), "branch {ver} cmd {cmd:#x}");
            assert_eq!(
                resp.out.status,
                c::NV_ERR_NOT_SUPPORTED,
                "branch {ver} cmd {cmd:#x} must answer NV_ERR_NOT_SUPPORTED"
            );
        }
        assert_eq!(
            rig.dispatched(),
            before,
            "branch {ver}: none of the 15 denied calls may reach the host driver under DEFAULT_COMPUTE"
        );

        // 2. Even with GRAPHICS enabled, both classes and the 10 isolation/topology/session/counter
        //    controls stay denied before reaching the host driver.
        let grig = Rig::with(
            CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::GRAPHICS),
            ver,
        );
        let gclient = grig.client();
        alloc_device_and_subdevice(&grig, gclient, dev, sub);
        let gbefore = grig.dispatched();
        for (idx, &(class, size)) in [
            (c::AMPERE_SMC_MONITOR_SESSION, 8usize),
            (c::NV04_DISPLAY_COMMON.raw(), 0usize),
        ]
        .iter()
        .enumerate()
        {
            let payload = vec![0u8; size];
            let resp = grig.alloc(
                gclient,
                dev,
                0x6100 + idx as u32,
                class,
                (size > 0).then_some(payload.as_slice()),
            );
            assert_eq!(resp.ret, Ok(0), "branch {ver} graphics class {class:#x}");
            assert_eq!(
                resp.out.status,
                c::NV_ERR_INVALID_CLASS,
                "branch {ver} graphics class {class:#x} must answer NV_ERR_INVALID_CLASS"
            );
        }
        let mut always_denied: Vec<(u32, u32)> = vec![
            (gclient, c::NV0000_CTRL_CMD_GPUACCT_GET_ACCOUNTING_STATE),
            (sub, c::NV90E7_CTRL_CMD_BBX_GET_LAST_FLUSH_TIME),
            (sub, c::NV2080_CTRL_CMD_BUS_GET_PEX_COUNTERS),
            (sub, c::NV2080_CTRL_CMD_BUS_GET_PEX_UTIL_COUNTERS),
            (sub, c::NV2080_CTRL_CMD_BUS_GET_PCIE_REQ_ATOMICS_CAPS),
            (sub, c::NV2080_CTRL_GPU_GET_NVENC_SW_SESSION_STATS),
            (sub, c::NV2080_CTRL_GPU_GET_NVFBC_SW_SESSION_STATS),
            (sub, c::NV2080_CTRL_CMD_FB_GET_OFFLINED_PAGES),
        ];
        if major >= 570 {
            always_denied.push((sub, c::NV2080_CTRL_CMD_NVLINK_GET_PLATFORM_INFO));
        }
        if major >= 595 {
            always_denied.push((sub, c::NV90E7_CTRL_CMD_BBX_GET_TIME_DATA));
        }
        for &(obj, cmd) in &always_denied {
            let size = abi.rm_control(cmd).unwrap().max_payload as usize;
            let resp = grig.control(gclient, obj, cmd, &vec![0u8; size]);
            assert_eq!(resp.ret, Ok(0), "branch {ver} graphics cmd {cmd:#x}");
            assert_eq!(
                resp.out.status,
                c::NV_ERR_NOT_SUPPORTED,
                "branch {ver} graphics cmd {cmd:#x} must answer NV_ERR_NOT_SUPPORTED"
            );
        }
        assert_eq!(
            grig.dispatched(),
            gbefore,
            "branch {ver}: isolation/topology denials must stay refused even with GRAPHICS"
        );

        // 3. The 3 GRAPHICS-only read-only queries are forwarded when GRAPHICS is granted.
        let mut graphics_allowed: Vec<u32> = vec![c::NV2080_CTRL_CMD_GPU_GET_CHIP_DETAILS];
        if major >= 570 {
            graphics_allowed.push(c::NV2080_CTRL_CMD_BUS_GET_PCIE_CPL_ATOMICS_CAPS);
        }
        if major >= 580 {
            graphics_allowed.push(c::NV2080_CTRL_CMD_ECC_GET_REPAIR_STATUS);
        }
        for (i, &cmd) in graphics_allowed.iter().enumerate() {
            let size = abi.rm_control(cmd).unwrap().max_payload as usize;
            let resp = grig.control(gclient, sub, cmd, &vec![0u8; size]);
            assert_eq!(
                resp.ret,
                Ok(0),
                "branch {ver} graphics allowed cmd {cmd:#x}"
            );
            assert_eq!(
                resp.out.status, 0,
                "branch {ver} graphics allowed cmd {cmd:#x} must forward"
            );
            assert_eq!(
                grig.dispatched(),
                gbefore + (i as u64) + 1,
                "branch {ver} graphics allowed cmd {cmd:#x} must reach the driver"
            );
        }
    }
}
