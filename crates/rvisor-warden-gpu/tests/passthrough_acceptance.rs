#![forbid(unsafe_code)]

//! Acceptance tests for the GPU passthrough framework, driver-pinned extents,
//! RM object tree, NVIDIA & MIG virtualization, and TOCTOU safety.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::{ExtentRun, GuestRange, Prot, RegionId};
use rvisor_warden_gpu::nvidia::{
    GateState, GpuUuid, HostGpuConfig, IoctlCaller, MAX_GPU_ALLOC_BYTES, MigSliceAssignment,
    MockNvidiaBroker, NV_CLASS_COMPUTE_CONTEXT, NV_CLASS_DEVICE_MEMORY, NV_CLASS_GRAPHICS_CONTEXT,
    NV_CLASS_MIG_PARTITION_REF, NV_CLASS_VIDEO_CONTEXT, NV_CTRL_CMD_CHECKPOINT_SAVE,
    NV_ESC_ATTACH_GPUS_TO_FD, NV_ESC_CARD_INFO, NV_ESC_REGISTER_FD, NV_ESC_RM_ALLOC,
    NV_ESC_RM_ALLOC_MEMORY, NV_ESC_RM_CONTROL, NV_ESC_RM_DUP_OBJECT, NV_MAX_DEVICES,
    NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS, NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
    NV0000_CTRL_CMD_GPU_GET_PROBED_IDS, NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
    NV0000_CTRL_CMD_NVD_GET_DUMP, NV0000_CTRL_GPU_INVALID_ID, NV01_DEVICE_0, NV01_ROOT_CLIENT,
    NV0080_CTRL_CMD_BSP_GET_CAPS, NV2080_CTRL_CMD_GPU_GET_PARTITIONS, NV2080_CTRL_CMD_GR_GET_INFO,
    Nv0000GpuIdInfoV2, Nv0000GpuUuidParams, NvCardInfoEntry, NvMigPartitionEntry, NvRmAllocParams,
    NvRmControlHeader, NvidiaError, NvidiaProxy, UVM_ALLOC_MANAGED, UVM_FREE_MANAGED,
    UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE, UVM_INITIALIZE, UVM_REGISTER_GPU,
    UvmInitializeParams, UvmManagedAllocParams, VIRTUAL_GPU_ID_BASE,
};
use rvisor_warden_gpu::object_tree::{
    DeferredCleanup, NonCheckpointableReason, ObjectTreeError, RmClientHandle, RmObjectHandle,
    RmObjectKind, RmObjectTree,
};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, BrokerFdId, BrokerRole, BrokerTransport, CapabilityMask, GuestMemory,
    MAX_IOCTL_PARAM_BYTES, PassthroughDevice, PassthroughError, TransientMapId, TransientMapping,
    VirtualDeviceKind,
};
use rvisor_warden_gpu::pinned::{
    AddressSpaceId, ExtentMemoryOps, InMemoryExtentBacking, PinId, PinnedError, PinnedExtentTracker,
};

fn make_host_gpu(minor: u32, host_gpu_id: u32, uuid_tag: u8) -> HostGpuConfig {
    let mut uuid = [0u8; 16];
    uuid[0] = 0xAA;
    uuid[15] = uuid_tag;
    HostGpuConfig {
        host_minor: minor,
        host_gpu_id,
        pci_domain: 0,
        pci_bus: (0x10 + minor) as u8,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2330, // H100 class PCI ID
        model_name: "NVIDIA H100 80GB HBM3".into(),
        driver_version: "580.65.06".into(),
        uuid: GpuUuid(uuid),
        total_vram_bytes: 80 * 1024 * 1024 * 1024,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    }
}

fn encode_rm_control(cmd: u32, payload: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; NvRmControlHeader::WIRE_LEN + payload.len()];
    let hdr = NvRmControlHeader {
        h_client: 0xC100,
        h_object: 0xC100,
        cmd,
        flags: 0,
        params_size: payload.len() as u32,
        status: 0,
    };
    hdr.encode(&mut buf[..NvRmControlHeader::WIRE_LEN]);
    buf[NvRmControlHeader::WIRE_LEN..].copy_from_slice(payload);
    buf
}

#[test]
fn gpu_enumeration_and_strict_zero_based_renumbering() {
    // Host has 4 physical GPUs (minors 0..=3).
    let host_gpus = vec![
        make_host_gpu(0, 0x0000_0100, 0x10),
        make_host_gpu(1, 0x0000_0200, 0x20),
        make_host_gpu(2, 0x0000_0300, 0x30),
        make_host_gpu(3, 0x0000_0400, 0x40),
    ];

    // Sandbox is assigned ONLY physical GPUs 2 and 3.
    let broker = MockNvidiaBroker::new(host_gpus.clone());
    let assigned = vec![host_gpus[2].clone(), host_gpus[3].clone()];
    let proxy = NvidiaProxy::new(broker, assigned, CapabilityMask::DEFAULT_COMPUTE);

    // Assigned GPUs MUST be strictly renumbered 0..N.
    assert_eq!(proxy.assigned_gpus().len(), 2);
    assert_eq!(proxy.assigned_gpus()[0].virtual_index, 0);
    assert_eq!(proxy.assigned_gpus()[0].host_minor, 2);
    assert_eq!(proxy.assigned_gpus()[1].virtual_index, 1);
    assert_eq!(proxy.assigned_gpus()[1].host_minor, 3);

    // Opening /dev/nvidia0 and /dev/nvidia1 succeeds; /dev/nvidia2 and /dev/nvidia3 MUST fail.
    let ctl = proxy.open_ctl(0).unwrap();
    let gpu0_fd = proxy.open_gpu(0, 0).unwrap();
    let gpu1_fd = proxy.open_gpu(1, 0).unwrap();
    assert_eq!(gpu0_fd.virtual_minor, 0);
    assert_eq!(gpu1_fd.virtual_minor, 1);
    assert!(matches!(
        proxy.open_gpu(2, 0),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));
    assert!(matches!(
        proxy.open_gpu(3, 0),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    let mem = AtomicGuestMemory::new(0x10_0000, 64 * 1024);

    // 1. NV_ESC_CARD_INFO exposes ONLY virtual minors 0 and 1, hiding host GPUs 0 and 1.
    let card_info_len = NV_MAX_DEVICES * NvCardInfoEntry::WIRE_LEN;
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_CARD_INFO,
            0x10_0000,
            card_info_len,
            &mem,
        )
        .unwrap();
    let mut raw = vec![0u8; card_info_len];
    mem.read_bytes(0x10_0000, &mut raw).unwrap();
    let mut valid_entries = Vec::new();
    for i in 0..NV_MAX_DEVICES {
        let e = NvCardInfoEntry::decode(
            &raw[i * NvCardInfoEntry::WIRE_LEN..(i + 1) * NvCardInfoEntry::WIRE_LEN],
        )
        .unwrap();
        if e.valid != 0 {
            valid_entries.push((i, e));
        }
    }
    assert_eq!(valid_entries.len(), 2);
    assert_eq!(valid_entries[0].0, 0);
    assert_eq!(valid_entries[0].1.minor_number, 0);
    assert_eq!(valid_entries[0].1.gpu_id, VIRTUAL_GPU_ID_BASE);
    assert_eq!(valid_entries[1].0, 1);
    assert_eq!(valid_entries[1].1.minor_number, 1);
    assert_eq!(valid_entries[1].1.gpu_id, VIRTUAL_GPU_ID_BASE + 1);

    // 2. NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS and GET_PROBED_IDS return ONLY virtual IDs 0..N.
    for cmd in [
        NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
    ] {
        let buf = encode_rm_control(cmd, &[0u8; NV_MAX_DEVICES * 4]);
        mem.write_bytes(0x10_1000, &buf).unwrap();
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                NV_ESC_RM_CONTROL,
                0x10_1000,
                buf.len(),
                &mem,
            )
            .unwrap();
        let mut out = vec![0u8; buf.len()];
        mem.read_bytes(0x10_1000, &mut out).unwrap();
        let payload = &out[NvRmControlHeader::WIRE_LEN..];
        let id0 = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        let id1 = u32::from_le_bytes(payload[4..8].try_into().unwrap());
        assert_eq!(id0, VIRTUAL_GPU_ID_BASE);
        assert_eq!(id1, VIRTUAL_GPU_ID_BASE + 1);
        for slot in 2..NV_MAX_DEVICES {
            let id = u32::from_le_bytes(payload[slot * 4..slot * 4 + 4].try_into().unwrap());
            assert_eq!(id, NV0000_CTRL_GPU_INVALID_ID);
        }
    }

    // 3. NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 renumbers device_instance to 0 and 1,
    //    and rejects queries against unassigned host GPU 0.
    for (v_idx, v_gpu_id) in [(0u32, VIRTUAL_GPU_ID_BASE), (1u32, VIRTUAL_GPU_ID_BASE + 1)] {
        let mut payload = [0u8; Nv0000GpuIdInfoV2::WIRE_LEN];
        Nv0000GpuIdInfoV2 {
            gpu_id: v_gpu_id,
            ..Default::default()
        }
        .encode(&mut payload);
        let req = encode_rm_control(NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &payload);
        mem.write_bytes(0x10_2000, &req).unwrap();
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                NV_ESC_RM_CONTROL,
                0x10_2000,
                req.len(),
                &mem,
            )
            .unwrap();
        let mut resp = vec![0u8; req.len()];
        mem.read_bytes(0x10_2000, &mut resp).unwrap();
        let info = Nv0000GpuIdInfoV2::decode(&resp[NvRmControlHeader::WIRE_LEN..]).unwrap();
        assert_eq!(info.gpu_id, v_gpu_id);
        assert_eq!(info.device_instance, v_idx);
    }

    let mut bad_payload = [0u8; Nv0000GpuIdInfoV2::WIRE_LEN];
    Nv0000GpuIdInfoV2 {
        gpu_id: host_gpus[0].host_gpu_id,
        ..Default::default()
    }
    .encode(&mut bad_payload);
    let bad_req = encode_rm_control(NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &bad_payload);
    mem.write_bytes(0x10_2000, &bad_req).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x10_2000,
            bad_req.len(),
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // 4. UUID query returns ONLY assigned GPUs' UUIDs and rejects unassigned host GPUs.
    let mut uuid_payload = [0u8; Nv0000GpuUuidParams::WIRE_LEN];
    Nv0000GpuUuidParams {
        gpu_id: VIRTUAL_GPU_ID_BASE,
        flags: 0,
        uuid: GpuUuid([0; 16]),
    }
    .encode(&mut uuid_payload);
    let uuid_req = encode_rm_control(NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID, &uuid_payload);
    mem.write_bytes(0x10_3000, &uuid_req).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x10_3000,
            uuid_req.len(),
            &mem,
        )
        .unwrap();
    let mut uuid_resp = vec![0u8; uuid_req.len()];
    mem.read_bytes(0x10_3000, &mut uuid_resp).unwrap();
    let q = Nv0000GpuUuidParams::decode(&uuid_resp[NvRmControlHeader::WIRE_LEN..]).unwrap();
    assert_eq!(q.uuid, host_gpus[2].uuid);

    // 5. NV_ESC_ATTACH_GPUS_TO_FD translates virtual GPU ID to host GPU ID and rejects unassigned.
    mem.write_bytes(0x10_4000, &VIRTUAL_GPU_ID_BASE.to_le_bytes())
        .unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            gpu0_fd.guest_fd,
            NV_ESC_ATTACH_GPUS_TO_FD,
            0x10_4000,
            4,
            &mem,
        )
        .unwrap();
    let last = proxy
        .passthrough()
        .broker()
        .recorded_ioctls()
        .pop()
        .unwrap();
    assert_eq!(last.request, NV_ESC_ATTACH_GPUS_TO_FD);
    assert_eq!(
        u32::from_le_bytes(last.input_bytes[0..4].try_into().unwrap()),
        host_gpus[2].host_gpu_id
    );

    mem.write_bytes(0x10_4000, &host_gpus[0].host_gpu_id.to_le_bytes())
        .unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            gpu0_fd.guest_fd,
            NV_ESC_ATTACH_GPUS_TO_FD,
            0x10_4000,
            4,
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));
}

#[test]
fn two_tenants_on_two_mig_slices_stay_strictly_isolated() {
    let slice_a = MigSliceAssignment {
        gi_id: 1,
        ci_id: 0,
        gi_cap_minor: 1,
        ci_cap_minor: 2,
        slice_profile: "3g.40gb".into(),
        mig_uuid: GpuUuid([0xA1; 16]),
        memory_bytes: 40 * 1024 * 1024 * 1024,
    };
    let slice_b = MigSliceAssignment {
        gi_id: 2,
        ci_id: 0,
        gi_cap_minor: 3,
        ci_cap_minor: 4,
        slice_profile: "3g.40gb".into(),
        mig_uuid: GpuUuid([0xB2; 16]),
        memory_bytes: 40 * 1024 * 1024 * 1024,
    };

    let mut gpu_a = make_host_gpu(0, 0x0000_0100, 0x01);
    gpu_a.mig_slice = Some(slice_a.clone());
    let mut gpu_b = make_host_gpu(0, 0x0000_0100, 0x01);
    gpu_b.mig_slice = Some(slice_b.clone());

    let mut broker_a = MockNvidiaBroker::new(vec![gpu_a.clone()]);
    broker_a.add_host_mig_slice(gpu_a.host_gpu_id, slice_b.clone());
    let mut broker_b = MockNvidiaBroker::new(vec![gpu_b.clone()]);
    broker_b.add_host_mig_slice(gpu_b.host_gpu_id, slice_a.clone());

    let mig_caps = CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::MIG);
    let tenant_a = NvidiaProxy::new(broker_a, vec![gpu_a], mig_caps);
    let tenant_b = NvidiaProxy::new(broker_b, vec![gpu_b], mig_caps);

    // Capability device node isolation: each tenant can open ONLY its own GI/CI cap minors.
    tenant_a.open_mig_cap(1, 0).unwrap();
    tenant_a.open_mig_cap(2, 0).unwrap();
    assert!(matches!(
        tenant_a.open_mig_cap(3, 0),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));
    assert!(matches!(
        tenant_a.open_mig_cap(4, 0),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    tenant_b.open_mig_cap(3, 0).unwrap();
    tenant_b.open_mig_cap(4, 0).unwrap();
    assert!(matches!(
        tenant_b.open_mig_cap(1, 0),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));
    assert!(matches!(
        tenant_b.open_mig_cap(2, 0),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    let mem = AtomicGuestMemory::new(0x20_0000, 16 * 1024);
    let ctl_a = tenant_a.open_ctl(0).unwrap();
    let ctl_b = tenant_b.open_ctl(0).unwrap();

    // MIG partition enumeration returns ONLY each tenant's own slice!
    for (proxy, ctl, expected) in [(&tenant_a, &ctl_a, &slice_a), (&tenant_b, &ctl_b, &slice_b)] {
        let req = encode_rm_control(
            NV2080_CTRL_CMD_GPU_GET_PARTITIONS,
            &[0u8; NvMigPartitionEntry::TOTAL_WIRE_LEN],
        );
        mem.write_bytes(0x20_0000, &req).unwrap();
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                NV_ESC_RM_CONTROL,
                0x20_0000,
                req.len(),
                &mem,
            )
            .unwrap();
        let mut resp = vec![0u8; req.len()];
        mem.read_bytes(0x20_0000, &mut resp).unwrap();
        let payload = &resp[NvRmControlHeader::WIRE_LEN..];
        let count = u32::from_le_bytes(payload[0..4].try_into().unwrap());
        assert_eq!(count, 1);
        let entry =
            NvMigPartitionEntry::decode(&payload[4..4 + NvMigPartitionEntry::WIRE_LEN]).unwrap();
        assert_eq!(entry.valid, 1);
        assert_eq!(entry.gi_id, expected.gi_id);
        assert_eq!(entry.ci_id, expected.ci_id);
        assert_eq!(entry.uuid, expected.mig_uuid);

        // UUID query exposes the tenant's MIG Compute Instance UUID.
        let mut uuid_p = [0u8; Nv0000GpuUuidParams::WIRE_LEN];
        Nv0000GpuUuidParams {
            gpu_id: VIRTUAL_GPU_ID_BASE,
            flags: 0,
            uuid: GpuUuid([0; 16]),
        }
        .encode(&mut uuid_p);
        let uuid_req = encode_rm_control(NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID, &uuid_p);
        mem.write_bytes(0x20_1000, &uuid_req).unwrap();
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                NV_ESC_RM_CONTROL,
                0x20_1000,
                uuid_req.len(),
                &mem,
            )
            .unwrap();
        let mut uuid_resp = vec![0u8; uuid_req.len()];
        mem.read_bytes(0x20_1000, &mut uuid_resp).unwrap();
        let q = Nv0000GpuUuidParams::decode(&uuid_resp[NvRmControlHeader::WIRE_LEN..]).unwrap();
        assert_eq!(q.uuid, expected.mig_uuid);
    }

    // Tenant A allocates RootClient + its own MIG partition ref (succeeds),
    // and is DENIED when attempting to subscribe to Tenant B's GI 2 / CI 0!
    let alloc_root = NvRmAllocParams {
        h_root: 0x1001,
        h_object_parent: 0x1001,
        h_object_new: 0x1001,
        h_class: NV01_ROOT_CLIENT,
        ..Default::default()
    };
    mem.write_bytes(0x20_2000, &alloc_root.encode()).unwrap();
    tenant_a
        .ioctl(
            IoctlCaller::Guest,
            ctl_a.guest_fd,
            NV_ESC_RM_ALLOC,
            0x20_2000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        )
        .unwrap();

    let alloc_own_mig = NvRmAllocParams {
        h_root: 0x1001,
        h_object_parent: 0x1001,
        h_object_new: 0x2001,
        h_class: NV_CLASS_MIG_PARTITION_REF,
        arg0: u64::from(slice_a.gi_id),
        arg1: u64::from(slice_a.ci_id),
        ..Default::default()
    };
    mem.write_bytes(0x20_2000, &alloc_own_mig.encode()).unwrap();
    tenant_a
        .ioctl(
            IoctlCaller::Guest,
            ctl_a.guest_fd,
            NV_ESC_RM_ALLOC,
            0x20_2000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        )
        .unwrap();

    let alloc_other_mig = NvRmAllocParams {
        h_root: 0x1001,
        h_object_parent: 0x1001,
        h_object_new: 0x2002,
        h_class: NV_CLASS_MIG_PARTITION_REF,
        arg0: u64::from(slice_b.gi_id),
        arg1: u64::from(slice_b.ci_id),
        ..Default::default()
    };
    mem.write_bytes(0x20_2000, &alloc_other_mig.encode())
        .unwrap();
    assert!(matches!(
        tenant_a.ioctl(
            IoctlCaller::Guest,
            ctl_a.guest_fd,
            NV_ESC_RM_ALLOC,
            0x20_2000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));
}

#[test]
fn toctou_immunity_under_concurrent_hostile_mutator_assault() {
    // Host has 2 GPUs; sandbox is assigned ONLY host GPU 1 (host_gpu_id = 0x2222).
    let unassigned = make_host_gpu(0, 0x1111, 0x01);
    let assigned = make_host_gpu(1, 0x2222, 0x02);
    let assigned_host_id = assigned.host_gpu_id;

    let broker = MockNvidiaBroker::new(vec![unassigned, assigned.clone()]);
    broker.set_record_log(false); // High-volume concurrent stress loop.

    // Driver-side audit hook: EVERY single byte reaching the host driver MUST have
    // passed validation and translation. Any unassigned GPU ID, debug control, or
    // corrupted params_size increments `audit_violations`.
    broker.set_audit_hook(Arc::new(move |request, param_buf| {
        if request == NV_ESC_RM_CONTROL {
            let Ok(hdr) = NvRmControlHeader::decode(param_buf) else {
                return false;
            };
            if hdr.cmd != NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2
                || hdr.params_size as usize != Nv0000GpuIdInfoV2::WIRE_LEN
            {
                return false;
            }
            let Ok(info) = Nv0000GpuIdInfoV2::decode(&param_buf[NvRmControlHeader::WIRE_LEN..])
            else {
                return false;
            };
            info.gpu_id == assigned_host_id
        } else {
            false
        }
    }));

    let proxy = Arc::new(NvidiaProxy::new(
        broker,
        vec![assigned],
        CapabilityMask::DEFAULT_COMPUTE,
    ));
    let ctl = proxy.open_ctl(0).unwrap();

    // Shared untrusted guest memory containing 4 per-caller parameter slots.
    let mem = Arc::new(AtomicGuestMemory::new(0x40_0000, 4096));

    // Pre-build a valid request block and a hostile tampered request block.
    let mut valid_payload = [0u8; Nv0000GpuIdInfoV2::WIRE_LEN];
    Nv0000GpuIdInfoV2 {
        gpu_id: VIRTUAL_GPU_ID_BASE,
        ..Default::default()
    }
    .encode(&mut valid_payload);
    let valid_req = encode_rm_control(NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &valid_payload);

    let mut hostile_payload = [0u8; Nv0000GpuIdInfoV2::WIRE_LEN];
    Nv0000GpuIdInfoV2 {
        gpu_id: 0x1111, // Unassigned host GPU 0!
        ..Default::default()
    }
    .encode(&mut hostile_payload);
    let mut hostile_req = encode_rm_control(NV0000_CTRL_CMD_NVD_GET_DUMP, &hostile_payload);
    // Also corrupt params_size to 1 GiB in hostile variant.
    hostile_req[16..20].copy_from_slice(&(1024u32 * 1024 * 1024).to_le_bytes());

    let req_len = valid_req.len();
    for slot in 0..4u64 {
        mem.write_bytes(0x40_0000 + slot * 256, &valid_req).unwrap();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let mutation_count = Arc::new(AtomicU64::new(0));

    // Spawn a hostile guest mutator thread continuously flipping guest parameter bytes
    // between valid and malicious values across all 4 slots while ioctls are in flight!
    let mutator_mem = Arc::clone(&mem);
    let mutator_stop = Arc::clone(&stop);
    let mutator_count = Arc::clone(&mutation_count);
    let valid_for_mut = valid_req.clone();
    let hostile_for_mut = hostile_req.clone();
    let mutator = thread::spawn(move || {
        let mut iter = 0u64;
        while !mutator_stop.load(Ordering::Relaxed) {
            let slot = (iter & 3) * 256;
            let bytes = if (iter & 1) == 0 {
                &hostile_for_mut
            } else {
                &valid_for_mut
            };
            let _ = mutator_mem.write_bytes(0x40_0000 + slot, bytes);
            iter += 1;
        }
        mutator_count.store(iter, Ordering::Release);
    });

    // Spawn 4 concurrent guest caller threads executing 1,000 ioctls each (4,000 total).
    let ok_calls = Arc::new(AtomicU64::new(0));
    let rejected_calls = Arc::new(AtomicU64::new(0));
    let mut callers = Vec::new();
    for slot in 0..4u64 {
        let p = Arc::clone(&proxy);
        let m = Arc::clone(&mem);
        let ok_c = Arc::clone(&ok_calls);
        let rej_c = Arc::clone(&rejected_calls);
        let valid_seed = valid_req.clone();
        callers.push(thread::spawn(move || {
            let addr = 0x40_0000 + slot * 256;
            for _ in 0..1000 {
                // Guest writes valid request right before invoking ioctl while mutator races it.
                let _ = m.write_bytes(addr, &valid_seed);
                match p.ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    NV_ESC_RM_CONTROL,
                    addr,
                    req_len,
                    m.as_ref(),
                ) {
                    Ok(0) => {
                        ok_c.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(
                        PassthroughError::IoctlDenied { .. }
                        | PassthroughError::ValidationFailed(_)
                        | PassthroughError::DeviceNotAssigned(_)
                        | PassthroughError::ParamTooLarge { .. },
                    ) => {
                        rej_c.fetch_add(1, Ordering::Relaxed);
                    }
                    other => panic!("unexpected ioctl outcome during TOCTOU assault: {other:?}"),
                }
            }
        }));
    }

    for h in callers {
        h.join().unwrap();
    }
    stop.store(true, Ordering::Release);
    mutator.join().unwrap();

    let total_ok = ok_calls.load(Ordering::Acquire);
    let total_rej = rejected_calls.load(Ordering::Acquire);
    let total_mutations = mutation_count.load(Ordering::Acquire);

    assert_eq!(total_ok + total_rej, 4000);
    assert!(total_ok > 0, "expected validated calls to succeed");
    assert!(
        total_mutations > 1000,
        "mutator must have actively raced guest memory (mutations={total_mutations})"
    );
    // CRITICAL INVARIANT: ZERO corrupted/unvalidated bytes ever reached the host driver!
    assert_eq!(
        proxy.passthrough().broker().audit_violations(),
        0,
        "TOCTOU violation detected at host driver!"
    );
    assert_eq!(proxy.passthrough().dispatched_ioctl_count(), total_ok);
}

#[test]
fn capability_filter_and_one_mib_cap_refuse_debug_and_unauthorized_controls() {
    let gpu = make_host_gpu(0, 0x0000_0100, 0x01);
    let broker = MockNvidiaBroker::new(vec![gpu.clone()]);
    let proxy = NvidiaProxy::new(broker, vec![gpu.clone()], CapabilityMask::DEFAULT_COMPUTE);
    let ctl = proxy.open_ctl(0).unwrap();
    let mem = AtomicGuestMemory::new(0x50_0000, 4096);

    // 1. 1 GiB debug dump parameter block MUST be refused BEFORE touching broker!
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x50_0000,
            1024 * 1024 * 1024, // 1 GiB!
            &mem,
        ),
        Err(PassthroughError::ParamTooLarge {
            max: MAX_IOCTL_PARAM_BYTES,
            ..
        })
    ));

    // Even MAX_IOCTL_PARAM_BYTES + 1 is refused immediately.
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x50_0000,
            MAX_IOCTL_PARAM_BYTES + 1,
            &mem,
        ),
        Err(PassthroughError::ParamTooLarge { .. })
    ));

    // 2. NVD debug dump command is refused by allowlist even with a tiny parameter block.
    let dump_req = encode_rm_control(NV0000_CTRL_CMD_NVD_GET_DUMP, &[0u8; 32]);
    mem.write_bytes(0x50_0000, &dump_req).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x50_0000,
            dump_req.len(),
            &mem,
        ),
        Err(PassthroughError::IoctlDenied { .. })
    ));

    // 3. Graphics, Video, and MIG controls are denied on DEFAULT_COMPUTE sandbox.
    for (cmd, expected_cap) in [
        (NV2080_CTRL_CMD_GR_GET_INFO, CapabilityMask::GRAPHICS),
        (NV0080_CTRL_CMD_BSP_GET_CAPS, CapabilityMask::VIDEO),
        (NV2080_CTRL_CMD_GPU_GET_PARTITIONS, CapabilityMask::MIG),
    ] {
        let req = encode_rm_control(cmd, &[0u8; 32]);
        mem.write_bytes(0x50_0000, &req).unwrap();
        assert_eq!(
            proxy.ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                NV_ESC_RM_CONTROL,
                0x50_0000,
                req.len(),
                &mem,
            ),
            Err(PassthroughError::IoctlDenied {
                request: u64::from(cmd),
                required: expected_cap,
            })
        );
    }

    // 4. Graphics & Video RM object allocations are denied without those capabilities.
    for (h_class, expected_cap) in [
        (NV_CLASS_GRAPHICS_CONTEXT, CapabilityMask::GRAPHICS),
        (NV_CLASS_VIDEO_CONTEXT, CapabilityMask::VIDEO),
    ] {
        let p = NvRmAllocParams {
            h_root: 0x10,
            h_object_parent: 0x10,
            h_object_new: 0x20,
            h_class,
            ..Default::default()
        };
        mem.write_bytes(0x50_0000, &p.encode()).unwrap();
        assert_eq!(
            proxy.ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                NV_ESC_RM_ALLOC,
                0x50_0000,
                NvRmAllocParams::WIRE_LEN,
                &mem,
            ),
            Err(PassthroughError::IoctlDenied {
                request: u64::from(h_class),
                required: expected_cap,
            })
        );
    }

    // Zero calls should have reached the host broker!
    assert_eq!(proxy.passthrough().dispatched_ioctl_count(), 0);
    assert!(proxy.passthrough().broker().recorded_ioctls().is_empty());

    // 5. Enabling GRAPHICS + VIDEO permits those controls while still refusing NVD dump.
    let gv_caps = CapabilityMask::DEFAULT_COMPUTE
        .union(CapabilityMask::GRAPHICS)
        .union(CapabilityMask::VIDEO);
    let gv_proxy = NvidiaProxy::new(MockNvidiaBroker::new(vec![gpu.clone()]), vec![gpu], gv_caps);
    let gv_ctl = gv_proxy.open_ctl(0).unwrap();
    for cmd in [NV2080_CTRL_CMD_GR_GET_INFO, NV0080_CTRL_CMD_BSP_GET_CAPS] {
        let req = encode_rm_control(cmd, &[0u8; 32]);
        mem.write_bytes(0x50_0000, &req).unwrap();
        gv_proxy
            .ioctl(
                IoctlCaller::Guest,
                gv_ctl.guest_fd,
                NV_ESC_RM_CONTROL,
                0x50_0000,
                req.len(),
                &mem,
            )
            .unwrap();
    }
    assert_eq!(gv_proxy.passthrough().dispatched_ioctl_count(), 2);
}

#[test]
fn uvm_forces_multi_process_sharing_mode_and_tracks_checkpoint_blocker() {
    let gpu0 = make_host_gpu(0, 0x0100, 0x01);
    let gpu1 = make_host_gpu(1, 0x0200, 0x02);
    let broker = MockNvidiaBroker::new(vec![gpu0.clone(), gpu1.clone()]);
    let proxy = NvidiaProxy::new(broker, vec![gpu1.clone()], CapabilityMask::DEFAULT_COMPUTE);

    let uvm = proxy.open_uvm(0).unwrap();
    let mem = AtomicGuestMemory::new(0x60_0000, 4096);

    // Guest invokes UVM_INITIALIZE with flags = 0; proxy MUST force multi-process sharing mode!
    let init = UvmInitializeParams {
        flags: 0,
        rm_status: 0,
        reserved: 0,
    };
    mem.write_bytes(0x60_0000, &init.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            UVM_INITIALIZE,
            0x60_0000,
            UvmInitializeParams::WIRE_LEN,
            &mem,
        )
        .unwrap();

    assert_ne!(
        proxy.passthrough().broker().last_uvm_init_flags()
            & UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE,
        0
    );
    assert!(proxy.uvm_initialized_with_sharing());

    // UVM_REGISTER_GPU accepts assigned GPU UUID and rejects unassigned GPU 0 UUID.
    mem.write_bytes(0x60_0100, gpu1.uuid.as_bytes()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            UVM_REGISTER_GPU,
            0x60_0100,
            16,
            &mem,
        )
        .unwrap();

    mem.write_bytes(0x60_0100, gpu0.uuid.as_bytes()).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            UVM_REGISTER_GPU,
            0x60_0100,
            16,
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // Allocating UVM managed memory records UvmAllocation and blocks checkpointing.
    let alloc = UvmManagedAllocParams {
        h_client: 0x7001,
        h_object: 0x7002,
        bytes: 32 * 1024 * 1024,
        rm_status: 0,
        reserved: 0,
    };
    mem.write_bytes(0x60_0200, &alloc.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            UVM_ALLOC_MANAGED,
            0x60_0200,
            UvmManagedAllocParams::WIRE_LEN,
            &mem,
        )
        .unwrap();

    assert_eq!(
        proxy.with_object_tree(|t| t.total_uvm_bytes()),
        32 * 1024 * 1024
    );
    let blockers = proxy.check_checkpointable().unwrap_err();
    assert_eq!(
        blockers,
        vec![NonCheckpointableReason::UvmAllocation {
            client: RmClientHandle(0x7001),
            object: RmObjectHandle(0x7002),
            bytes: 32 * 1024 * 1024,
        }]
    );

    // Freeing the UVM allocation clears the blocker cleanly.
    proxy
        .ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            UVM_FREE_MANAGED,
            0x60_0200,
            UvmManagedAllocParams::WIRE_LEN,
            &mem,
        )
        .unwrap();
    assert_eq!(proxy.with_object_tree(|t| t.total_uvm_bytes()), 0);
    assert!(proxy.check_checkpointable().is_ok());
}

#[test]
fn rm_object_tree_diamond_cascade_teardown_and_snapshot_roundtrip() {
    let mut tree = RmObjectTree::new();
    let c1 = RmClientHandle(0x100);
    let c2 = RmClientHandle(0x200);
    tree.create_client(c1).unwrap();
    tree.create_client(c2).unwrap();

    let dev = RmObjectHandle(1);
    let vram_a = RmObjectHandle(2);
    let vram_b = RmObjectHandle(3);
    let ctx_left = RmObjectHandle(4);
    let ctx_right = RmObjectHandle(5);
    let leaf_pin = RmObjectHandle(6);
    let event_desc = RmObjectHandle(7);

    tree.alloc_object(
        c1,
        RmObjectHandle(c1.0),
        dev,
        RmObjectKind::Device {
            virtual_gpu_index: 0,
        },
    )
    .unwrap();
    let vram_a_slot = tree
        .alloc_object(
            c1,
            dev,
            vram_a,
            RmObjectKind::DeviceMemory { bytes: 128 << 20 },
        )
        .unwrap();
    tree.alloc_object(
        c2,
        RmObjectHandle(c2.0),
        vram_b,
        RmObjectKind::DeviceMemory { bytes: 64 << 20 },
    )
    .unwrap();
    tree.alloc_object(c1, dev, ctx_left, RmObjectKind::ComputeContext)
        .unwrap();
    tree.alloc_object(c1, dev, ctx_right, RmObjectKind::ComputeContext)
        .unwrap();
    tree.alloc_object(
        c1,
        ctx_left,
        leaf_pin,
        RmObjectKind::HostPinnedMemory { pin_id: PinId(99) },
    )
    .unwrap();
    tree.alloc_object(
        c1,
        ctx_right,
        event_desc,
        RmObjectKind::EventOsDescriptor {
            broker_fd: BrokerFdId(55),
        },
    )
    .unwrap();

    // Diamond dependency: both ctx_left and ctx_right depend on vram_a, and leaf_pin also depends on ctx_right.
    tree.add_dependency((c1, ctx_left), (c1, vram_a)).unwrap();
    tree.add_dependency((c1, ctx_right), (c1, vram_a)).unwrap();
    tree.add_dependency((c1, leaf_pin), (c1, ctx_right))
        .unwrap();

    assert_eq!(tree.client_vram_bytes(c1), 128 << 20);
    assert_eq!(tree.client_vram_bytes(c2), 64 << 20);
    assert_eq!(tree.total_device_vram_bytes(), 192 << 20);

    // Snapshot & restore round-trip before teardown preserves full graph and accounting.
    let snap = tree.snapshot_state();
    let cloned = RmObjectTree::from_snapshot(&snap).unwrap();
    assert_eq!(cloned.total_device_vram_bytes(), 192 << 20);
    assert_eq!(cloned.live_count(), tree.live_count());
    assert!(cloned.check_checkpointable().is_ok());

    // Freeing vram_a cascades across diamond without double-free, emits deferred cleanups,
    // and leaves client c2's VRAM completely intact.
    let report = tree.free_object(c1, vram_a).unwrap();
    assert_eq!(report.reclaimed_device_vram_bytes, 128 << 20);
    assert_eq!(tree.client_vram_bytes(c1), 0);
    assert_eq!(tree.client_vram_bytes(c2), 64 << 20);
    assert_eq!(tree.total_device_vram_bytes(), 64 << 20);
    assert!(
        report
            .deferred_cleanups
            .contains(&DeferredCleanup::UnpinHostMemory { pin_id: PinId(99) })
    );
    assert!(
        report
            .deferred_cleanups
            .contains(&DeferredCleanup::CloseEventDescriptor {
                broker_fd: BrokerFdId(55),
            })
    );
    assert!(tree.get_by_slot(vram_a_slot).is_none());
}

#[test]
fn pinned_extents_fork_eager_copy_prevents_parent_cow_divergence_and_captures_dma() {
    let mut backing = InMemoryExtentBacking::new();
    let parent_as = AddressSpaceId(10);
    let child_as = AddressSpaceId(20);
    let range = GuestRange::new(0x7000_0000, 8192);

    // Start with a CoW-shared extent (e.g. inherited from a template).
    let initial_shared = backing.alloc_extent(parent_as, range, vec![0x42; 8192], true);
    assert!(backing.is_extent_shared(initial_shared));

    let mut tracker = PinnedExtentTracker::new();
    let owner_fd = BrokerFdId(12);

    // 1. Pinning breaks CoW sharing BEFORE handing the pages to the device driver.
    let pin = tracker
        .pin_range(
            owner_fd,
            parent_as,
            range,
            initial_shared,
            Some((0x100, 0x200)),
            &mut backing,
        )
        .unwrap();
    assert_ne!(pin.extent, initial_shared);
    assert!(!backing.is_extent_shared(pin.extent));

    // 2. Guest fork MUST eagerly copy pinned ranges for the child and NEVER mark parent shared!
    let copied = tracker
        .on_guest_fork(parent_as, child_as, &mut backing)
        .unwrap();
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].parent_extent, pin.extent);
    assert_ne!(copied[0].child_extent, pin.extent);
    assert!(!backing.is_extent_shared(pin.extent));
    assert!(!backing.is_extent_shared(copied[0].child_extent));

    // 3. Parent's next CPU write stays on the EXACT driver-pinned extent
    //    (zero CoW relocation away from DMA pages), while child's eager copy is untouched.
    let parent_written_extent = backing
        .simulate_guest_cpu_write(parent_as, range.start, 0, &[0x99, 0x88, 0x77, 0x66])
        .unwrap();
    assert_eq!(
        parent_written_extent, pin.extent,
        "parent CPU write after fork must NOT CoW-relocate away from driver-pinned extent"
    );
    assert_eq!(
        &backing.extent_bytes(copied[0].child_extent).unwrap()[..4],
        &[0x42, 0x42, 0x42, 0x42]
    );

    // 4. Device writes DMA bytes directly to parent's pinned extent (bypassing page tables).
    backing
        .simulate_dma_write(pin.extent, 16, &[0xCA, 0xFE, 0xBA, 0xBE])
        .unwrap();

    // Pause copy MUST refuse when device is not quiesced, and capture DMA bytes when quiesced.
    assert_eq!(
        tracker.copy_pinned_during_pause(false, &backing),
        Err(PinnedError::DeviceNotQuiesced)
    );
    let captured = tracker.copy_pinned_during_pause(true, &backing).unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(&captured[0].bytes[0..4], &[0x99, 0x88, 0x77, 0x66]);
    assert_eq!(&captured[0].bytes[16..20], &[0xCA, 0xFE, 0xBA, 0xBE]);

    // 5. Host FD close MUST refuse while pinned extents remain, and pass once unpinned.
    assert!(matches!(
        tracker.assert_unpinned_before_close(owner_fd),
        Err(PinnedError::LeakedPinsOnClose { fd, .. }) if fd == owner_fd
    ));
    let released = tracker.unpin_all_for_fd(owner_fd);
    assert_eq!(released.len(), 1);
    tracker.assert_unpinned_before_close(owner_fd).unwrap();
}

#[test]
fn snapshot_gate_holds_guest_state_creation_while_helper_passes_through() {
    let gpu = make_host_gpu(0, 0x0100, 0x01);
    let proxy = Arc::new(NvidiaProxy::new(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    ));
    let ctl = proxy.open_ctl(0).unwrap();
    let mem = Arc::new(AtomicGuestMemory::new(0x70_0000, 4096));

    // Gate MUST NOT arm before locks succeed.
    assert_eq!(
        proxy.arm_gate_after_locks(false),
        Err(NvidiaError::GateArmedBeforeLocks)
    );
    proxy.arm_gate_after_locks(true).unwrap();

    // Seed RootClient directly so guest's alloc is valid once gate opens.
    let alloc_root = NvRmAllocParams {
        h_root: 0x3001,
        h_object_parent: 0x3001,
        h_object_new: 0x3001,
        h_class: NV01_ROOT_CLIENT,
        ..Default::default()
    };
    mem.write_bytes(0x70_0000, &alloc_root.encode()).unwrap();

    // Guest thread attempts state-creating NV_ESC_RM_ALLOC while gate is armed -> blocks!
    let p_bg = Arc::clone(&proxy);
    let m_bg = Arc::clone(&mem);
    let guest_done = Arc::new(AtomicBool::new(false));
    let guest_done_bg = Arc::clone(&guest_done);
    let guest_handle = thread::spawn(move || {
        p_bg.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x70_0000,
            NvRmAllocParams::WIRE_LEN,
            m_bg.as_ref(),
        )
        .unwrap();
        guest_done_bg.store(true, Ordering::Release);
    });

    // Wait deterministically until the guest thread is parked inside the gate.
    let wait_start = Instant::now();
    while proxy.gate().held_waiter_count() == 0 {
        assert!(
            wait_start.elapsed() < Duration::from_secs(2),
            "guest thread did not enter SnapshotGate"
        );
        thread::yield_now();
    }
    assert!(!guest_done.load(Ordering::Acquire));

    // While guest is held, CheckpointHelper ioctl passes straight through cleanly!
    let helper_req = encode_rm_control(NV_CTRL_CMD_CHECKPOINT_SAVE, &[0u8; 16]);
    mem.write_bytes(0x70_0200, &helper_req).unwrap();
    proxy
        .ioctl(
            IoctlCaller::CheckpointHelper,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0x70_0200,
            helper_req.len(),
            mem.as_ref(),
        )
        .unwrap();
    assert_eq!(proxy.passthrough().broker().checkpoint_helper_calls(), 1);
    assert!(!guest_done.load(Ordering::Acquire));

    // Open gate -> held guest thread wakes and finishes cleanly!
    proxy.open_gate();
    guest_handle.join().unwrap();
    assert!(guest_done.load(Ordering::Acquire));
    assert_eq!(proxy.gate().held_waiter_count(), 0);

    // Follow-up Device + ComputeContext + DeviceMemory allocation through NV_ESC_RM_ALLOC
    // populates the RM object tree and exact VRAM tracking.
    let alloc_dev = NvRmAllocParams {
        h_root: 0x3001,
        h_object_parent: 0x3001,
        h_object_new: 0x3002,
        h_class: NV01_DEVICE_0,
        arg0: 0,
        ..Default::default()
    };
    mem.write_bytes(0x70_0000, &alloc_dev.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x70_0000,
            NvRmAllocParams::WIRE_LEN,
            mem.as_ref(),
        )
        .unwrap();

    let alloc_ctx = NvRmAllocParams {
        h_root: 0x3001,
        h_object_parent: 0x3002,
        h_object_new: 0x3003,
        h_class: NV_CLASS_COMPUTE_CONTEXT,
        ..Default::default()
    };
    mem.write_bytes(0x70_0000, &alloc_ctx.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x70_0000,
            NvRmAllocParams::WIRE_LEN,
            mem.as_ref(),
        )
        .unwrap();

    let alloc_vram = NvRmAllocParams {
        h_root: 0x3001,
        h_object_parent: 0x3002,
        h_object_new: 0x3004,
        h_class: NV_CLASS_DEVICE_MEMORY,
        arg0: 256 * 1024 * 1024,
        ..Default::default()
    };
    mem.write_bytes(0x70_0000, &alloc_vram.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x70_0000,
            NvRmAllocParams::WIRE_LEN,
            mem.as_ref(),
        )
        .unwrap();

    assert_eq!(proxy.total_device_vram_bytes(), 256 * 1024 * 1024);
}

#[test]
fn broker_standby_commit_rule_transient_mirror_raii_and_poll_latch() {
    let gpu = make_host_gpu(0, 0x0100, 0x01);
    let broker = MockNvidiaBroker::new(vec![gpu]);
    let pre_open_broker_fd = broker.open_device("/dev/nvidiactl", 0).unwrap();

    // Standby warden attaches during blue-green upgrade.
    let dev = PassthroughDevice::with_config(broker, BrokerRole::Standby, MAX_IOCTL_PARAM_BYTES);
    // Rebuilding FD side table in standby is allowed.
    let fd = dev.register_broker_fd(
        pre_open_broker_fd,
        VirtualDeviceKind::NvidiaCtl,
        255,
        CapabilityMask::DEFAULT_COMPUTE,
        0,
        false,
    );

    // Standby warden MUST NOT issue ioctls, map transient mirrors, arm poll, or take poll latches!
    assert!(matches!(
        dev.arm_poll(fd.guest_fd, 0x1),
        Err(PassthroughError::StandbyRoleViolation("arm_poll"))
    ));
    assert!(matches!(
        dev.take_poll_latch(fd.guest_fd),
        Err(PassthroughError::StandbyRoleViolation("take_poll_latch"))
    ));
    let ext = ExtentRun {
        region: RegionId(1),
        offset: 0,
        len: 4096,
    };
    assert!(matches!(
        dev.map_transient_guarded(ext, Prot::READ.union(Prot::WRITE)),
        Err(PassthroughError::StandbyRoleViolation("map_transient"))
    ));

    // After blue-green commit, operations proceed cleanly.
    dev.commit_active();
    assert_eq!(dev.role(), BrokerRole::Active);

    // Transient mirror mapping automatically tears down when RAII guard drops.
    {
        let guard = dev
            .map_transient_guarded(ext, Prot::READ.union(Prot::WRITE))
            .unwrap();
        assert_eq!(guard.mapping().len, 4096);
        assert_eq!(dev.broker().active_transient_map_count(), 1);
    }
    assert_eq!(dev.broker().active_transient_map_count(), 0);

    // Edge-triggered poll latch records and clears events cleanly.
    dev.arm_poll(fd.guest_fd, 0x0001).unwrap();
    assert_eq!(dev.take_poll_latch(fd.guest_fd).unwrap(), 0);
    dev.broker().inject_poll_event(pre_open_broker_fd, 0x0005);
    assert_eq!(dev.take_poll_latch(fd.guest_fd).unwrap(), 0x0005);
    assert_eq!(dev.take_poll_latch(fd.guest_fd).unwrap(), 0);
}

#[test]
fn host_identifiers_never_leak_into_guest_memory_and_mig_rejects_physical_uuid() {
    let mut mig_gpu = make_host_gpu(7, 0x0000_0777, 0x77);
    let physical_uuid = mig_gpu.uuid;
    let mig_uuid = GpuUuid([0xEE; 16]);
    mig_gpu.mig_slice = Some(MigSliceAssignment {
        gi_id: 2,
        ci_id: 1,
        gi_cap_minor: 11,
        ci_cap_minor: 12,
        slice_profile: "2g.20gb".into(),
        mig_uuid,
        memory_bytes: 20 * 1024 * 1024 * 1024,
    });

    let caps = CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::MIG);
    let proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![mig_gpu.clone()]),
        vec![mig_gpu],
        caps,
    );
    let ctl = proxy.open_ctl(0).unwrap();
    let gpu0 = proxy.open_gpu(0, 0).unwrap();
    let uvm = proxy.open_uvm(0).unwrap();
    let mem = AtomicGuestMemory::new(0x90_0000, 4096);

    // 1. NV_ESC_ATTACH_GPUS_TO_FD is WRITE_ONLY: host GPU ID 0x777 MUST NOT overwrite guest memory.
    mem.write_bytes(0x90_0000, &VIRTUAL_GPU_ID_BASE.to_le_bytes())
        .unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            gpu0.guest_fd,
            NV_ESC_ATTACH_GPUS_TO_FD,
            0x90_0000,
            4,
            &mem,
        )
        .unwrap();
    let mut after_attach = [0u8; 4];
    mem.read_bytes(0x90_0000, &mut after_attach).unwrap();
    assert_eq!(u32::from_le_bytes(after_attach), VIRTUAL_GPU_ID_BASE);

    // 2. NV_ESC_RM_ALLOC for NV01_DEVICE_0 translates arg0=0 -> host_minor=7 for driver,
    //    then reverse-translates arg0 back to 0 so host_minor=7 NEVER leaks to guest!
    let alloc_root = NvRmAllocParams {
        h_root: 0x5000,
        h_object_parent: 0x5000,
        h_object_new: 0x5000,
        h_class: NV01_ROOT_CLIENT,
        ..Default::default()
    };
    mem.write_bytes(0x90_0100, &alloc_root.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x90_0100,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        )
        .unwrap();

    let alloc_dev = NvRmAllocParams {
        h_root: 0x5000,
        h_object_parent: 0x5000,
        h_object_new: 0x5001,
        h_class: NV01_DEVICE_0,
        arg0: 0, // virtual GPU 0 (host_minor = 7)
        ..Default::default()
    };
    mem.write_bytes(0x90_0100, &alloc_dev.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x90_0100,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        )
        .unwrap();
    let mut out_raw = [0u8; NvRmAllocParams::WIRE_LEN];
    mem.read_bytes(0x90_0100, &mut out_raw).unwrap();
    let out_dev = NvRmAllocParams::decode(&out_raw).unwrap();
    assert_eq!(
        out_dev.arg0, 0,
        "host minor must not leak back into guest arg0"
    );

    // 3. Non-zero upper 32 bits on virtual GPU index or MIG GI/CI MUST fail (no u64->u32 truncation).
    let truncated_mig = NvRmAllocParams {
        h_root: 0x5000,
        h_object_parent: 0x5000,
        h_object_new: 0x5002,
        h_class: NV_CLASS_MIG_PARTITION_REF,
        arg0: (1u64 << 32) | 2, // upper 32 bits non-zero!
        arg1: 1,
        ..Default::default()
    };
    mem.write_bytes(0x90_0100, &truncated_mig.encode()).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0x90_0100,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // 4. UVM_REGISTER_GPU on MIG tenant rejects physical host UUID (no probing oracle)
    //    and accepts MIG UUID without copying physical UUID back to guest memory.
    mem.write_bytes(0x90_0200, physical_uuid.as_bytes())
        .unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            UVM_REGISTER_GPU,
            0x90_0200,
            16,
            &mem,
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    mem.write_bytes(0x90_0200, mig_uuid.as_bytes()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            UVM_REGISTER_GPU,
            0x90_0200,
            16,
            &mem,
        )
        .unwrap();
    let mut after_uvm = [0u8; 16];
    mem.read_bytes(0x90_0200, &mut after_uvm).unwrap();
    assert_eq!(
        GpuUuid(after_uvm),
        mig_uuid,
        "physical host UUID must never leak back into guest memory"
    );
}

#[test]
fn unimplemented_ioctls_device_kind_segregation_and_accounting_overflow_fail_closed() {
    let gpu = make_host_gpu(0, 0x0100, 0x01);
    let proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = proxy.open_ctl(0).unwrap();
    let uvm = proxy.open_uvm(0).unwrap();
    let custom = proxy
        .open_non_savable_device("/dev/nvidia-modeset", 99, 0)
        .unwrap();
    let mem = AtomicGuestMemory::new(0xA0_0000, 4096);

    // 1. Unimplemented RM/FD ioctls fail closed with IoctlDenied.
    for req in [
        NV_ESC_REGISTER_FD,
        NV_ESC_RM_ALLOC_MEMORY,
        NV_ESC_RM_DUP_OBJECT,
    ] {
        assert!(matches!(
            proxy.ioctl(IoctlCaller::Guest, ctl.guest_fd, req, 0xA0_0000, 32, &mem),
            Err(PassthroughError::IoctlDenied { .. })
        ));
    }

    // 2. Frontend ioctls rejected on UVM and Custom FDs; UVM ioctls rejected on frontend FDs.
    let card_len = NV_MAX_DEVICES * NvCardInfoEntry::WIRE_LEN;
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            NV_ESC_CARD_INFO,
            0xA0_0000,
            card_len,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            custom.guest_fd,
            NV_ESC_CARD_INFO,
            0xA0_0000,
            card_len,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            UVM_INITIALIZE,
            0xA0_0000,
            UvmInitializeParams::WIRE_LEN,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // 3. Duplicate RM handles and oversized allocations fail closed before broker dispatch.
    let alloc_root = NvRmAllocParams {
        h_root: 0x8000,
        h_object_parent: 0x8000,
        h_object_new: 0x8000,
        h_class: NV01_ROOT_CLIENT,
        ..Default::default()
    };
    mem.write_bytes(0xA0_0000, &alloc_root.encode()).unwrap();
    proxy
        .ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0xA0_0000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        )
        .unwrap();
    // Duplicate client rejected!
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0xA0_0000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));
    // Oversized VRAM allocation exceeding MAX_GPU_ALLOC_BYTES rejected!
    let huge_vram = NvRmAllocParams {
        h_root: 0x8000,
        h_object_parent: 0x8000,
        h_object_new: 0x8001,
        h_class: NV_CLASS_DEVICE_MEMORY,
        arg0: MAX_GPU_ALLOC_BYTES + 1,
        ..Default::default()
    };
    mem.write_bytes(0xA0_0000, &huge_vram.encode()).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0xA0_0000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // 4. Direct RmObjectTree checked arithmetic rejects u64 overflow cleanly with zero corruption.
    let mut tree = RmObjectTree::new();
    let c = RmClientHandle(1);
    tree.create_client(c).unwrap();
    tree.alloc_object(
        c,
        RmObjectHandle(1),
        RmObjectHandle(2),
        RmObjectKind::DeviceMemory {
            bytes: u64::MAX - 100,
        },
    )
    .unwrap();
    let live_before = tree.live_count();
    assert_eq!(
        tree.alloc_object(
            c,
            RmObjectHandle(1),
            RmObjectHandle(3),
            RmObjectKind::DeviceMemory { bytes: 200 },
        ),
        Err(ObjectTreeError::AccountingOverflow)
    );
    assert_eq!(tree.live_count(), live_before);
    assert_eq!(tree.total_device_vram_bytes(), u64::MAX - 100);
}

struct MaliciousResponseBroker {
    corrupt_params_size: bool,
    return_negative: bool,
}

impl BrokerTransport for MaliciousResponseBroker {
    fn open_device(&self, _path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        Ok(BrokerFdId(1))
    }
    fn close_fd(&self, _fd: BrokerFdId) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn ioctl(
        &self,
        _fd: BrokerFdId,
        _request: u64,
        _arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        if self.return_negative {
            // Mutate buffer with sentinel host secret; negative return MUST skip copy-out!
            param_buf.fill(0xFE);
            return Ok(-1);
        }
        if self.corrupt_params_size && param_buf.len() >= NvRmControlHeader::WIRE_LEN {
            // Corrupt response header params_size to u32::MAX to test OOB guard in translate_out!
            param_buf[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        }
        Ok(0)
    }
    fn import_fd(&self, _external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        Ok(BrokerFdId(2))
    }
    fn export_fd(&self, _fd: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(2)
    }
    fn map_transient(
        &self,
        extent: ExtentRun,
        _prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        Ok(TransientMapping {
            id: TransientMapId(1),
            broker_va: 0x1000,
            len: extent.len,
        })
    }
    fn unmap_transient(&self, _id: TransientMapId) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn arm_poll(&self, _fd: BrokerFdId, _events: u32) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn take_poll_latch(&self, _fd: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(0)
    }
    fn arena_base(&self) -> u64 {
        0x7F00_0000_0000
    }
    fn arena_capacity(&self) -> usize {
        4 * 1024 * 1024
    }
}

#[test]
fn malformed_broker_response_negative_ret_and_gpu_count_caps_never_panic_or_leak() {
    let gpu = make_host_gpu(0, 0x100, 0x01);
    let mem = AtomicGuestMemory::new(0xB0_0000, 4096);

    // 1. Corrupted response params_size returns ValidationFailed instead of slicing OOB.
    let bad_proxy = NvidiaProxy::new(
        MaliciousResponseBroker {
            corrupt_params_size: true,
            return_negative: false,
        },
        vec![gpu.clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = bad_proxy.open_ctl(0).unwrap();
    let mut payload = [0u8; Nv0000GpuIdInfoV2::WIRE_LEN];
    Nv0000GpuIdInfoV2 {
        gpu_id: VIRTUAL_GPU_ID_BASE,
        ..Default::default()
    }
    .encode(&mut payload);
    let req = encode_rm_control(NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &payload);
    mem.write_bytes(0xB0_0000, &req).unwrap();
    assert!(matches!(
        bad_proxy.ioctl(
            IoctlCaller::Guest,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0xB0_0000,
            req.len(),
            &mem,
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // 2. Negative ioctl return skips copy-out so untranslated host buffer does not overwrite guest!
    let neg_proxy = NvidiaProxy::new(
        MaliciousResponseBroker {
            corrupt_params_size: false,
            return_negative: true,
        },
        vec![gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let neg_ctl = neg_proxy.open_ctl(0).unwrap();
    mem.write_bytes(0xB0_0100, &req).unwrap();
    let ret = neg_proxy
        .ioctl(
            IoctlCaller::Guest,
            neg_ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0xB0_0100,
            req.len(),
            &mem,
        )
        .unwrap();
    assert_eq!(ret, -1);
    let mut guest_after = vec![0u8; req.len()];
    mem.read_bytes(0xB0_0100, &mut guest_after).unwrap();
    assert_eq!(
        guest_after, req,
        "negative ioctl return must NOT copy mutated private buffer back to guest"
    );

    // 3. > NV_MAX_DEVICES GPUs and > MAX_ENTRIES MIG slices cap cleanly to wire limits.
    let mut many_gpus = Vec::new();
    for i in 0..40u32 {
        let mut g = make_host_gpu(i, 0x1000 + i, i as u8);
        g.mig_slice = Some(MigSliceAssignment {
            gi_id: i,
            ci_id: 0,
            gi_cap_minor: i * 2,
            ci_cap_minor: i * 2 + 1,
            slice_profile: "1g.10gb".into(),
            mig_uuid: GpuUuid([i as u8; 16]),
            memory_bytes: 10 << 30,
        });
        many_gpus.push(g);
    }
    let big_proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(many_gpus.clone()),
        many_gpus,
        CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::MIG),
    );
    assert_eq!(big_proxy.assigned_gpus().len(), NV_MAX_DEVICES);
    let big_ctl = big_proxy.open_ctl(0).unwrap();
    big_proxy
        .ioctl(
            IoctlCaller::Guest,
            big_ctl.guest_fd,
            NV_ESC_CARD_INFO,
            0xB0_0000,
            NV_MAX_DEVICES * NvCardInfoEntry::WIRE_LEN,
            &mem,
        )
        .unwrap();
    let mig_req = encode_rm_control(
        NV2080_CTRL_CMD_GPU_GET_PARTITIONS,
        &[0u8; NvMigPartitionEntry::TOTAL_WIRE_LEN],
    );
    mem.write_bytes(0xB0_0800, &mig_req).unwrap();
    big_proxy
        .ioctl(
            IoctlCaller::Guest,
            big_ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0xB0_0800,
            mig_req.len(),
            &mem,
        )
        .unwrap();
    let mut mig_resp = vec![0u8; mig_req.len()];
    mem.read_bytes(0xB0_0800, &mut mig_resp).unwrap();
    let count = u32::from_le_bytes(
        mig_resp[NvRmControlHeader::WIRE_LEN..NvRmControlHeader::WIRE_LEN + 4]
            .try_into()
            .unwrap(),
    );
    assert_eq!(count as usize, NvMigPartitionEntry::MAX_ENTRIES);
}

#[test]
fn pinned_extents_overlap_rejection_sub_extent_offsets_and_self_fork_rejection() {
    let mut backing = InMemoryExtentBacking::new();
    let space = AddressSpaceId(1);
    let range_a = GuestRange::new(0x10_0000, 4096);
    let range_overlap = GuestRange::new(0x10_0000, 8192);

    // Allocate a shared 16 KiB backing and map a 4 KiB sub-extent at offset 4096.
    let mut raw = vec![0x11u8; 16_384];
    raw[4096..8192].fill(0x5A);
    let sub_ext = backing
        .alloc_sub_extent(space, range_a, raw, 4096, true)
        .unwrap();

    let mut tracker = PinnedExtentTracker::new();
    let fd = BrokerFdId(9);
    let pin = tracker
        .pin_range(fd, space, range_a, sub_ext, None, &mut backing)
        .unwrap();
    // break_sharing MUST have copied only the 4 KiB slice [4096..8192] filled with 0x5A!
    assert_eq!(pin.extent.len, 4096);
    assert_eq!(
        backing.extent_bytes(pin.extent).unwrap(),
        &vec![0x5Au8; 4096]
    );

    // Overlapping pin in the same address space MUST be rejected.
    let ext_b = backing.alloc_extent(
        space,
        GuestRange::new(0x20_0000, 8192),
        vec![0; 8192],
        false,
    );
    assert!(matches!(
        tracker.pin_range(fd, space, range_overlap, ext_b, None, &mut backing),
        Err(PinnedError::OverlappingPin { existing_pin, .. }) if existing_pin == pin.id
    ));
    assert_eq!(tracker.pins_overlapping(space, range_overlap).len(), 1);

    // Self-fork (parent == child) MUST be rejected.
    assert_eq!(
        tracker.on_guest_fork(space, space, &mut backing),
        Err(PinnedError::InvalidForkSpaces(space))
    );

    // Sub-extent DMA write respects extent.offset..extent.offset + extent.len.
    let range_c = GuestRange::new(0x30_0000, 4096);
    let sub_unshared = backing
        .alloc_sub_extent(space, range_c, vec![0x22; 16_384], 8192, false)
        .unwrap();
    let pin_c = tracker
        .pin_range(fd, space, range_c, sub_unshared, None, &mut backing)
        .unwrap();
    backing
        .simulate_dma_write(pin_c.extent, 0, &[0xDE, 0xAD, 0xBE, 0xEF])
        .unwrap();
    let captured = tracker.copy_pinned_during_pause(true, &backing).unwrap();
    let rec_c = captured.iter().find(|r| r.pin_id == pin_c.id).unwrap();
    assert_eq!(&rec_c.bytes[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn snapshot_gate_sticky_fence_open_gating_and_helper_bypass_scope() {
    let gpu = make_host_gpu(0, 0x100, 0x01);
    let proxy = Arc::new(NvidiaProxy::new(
        MockNvidiaBroker::new(vec![gpu.clone()]),
        vec![gpu],
        CapabilityMask::DEFAULT_COMPUTE,
    ));
    let ctl = proxy.open_ctl(0).unwrap();
    let mem = AtomicGuestMemory::new(0xC0_0000, 4096);

    // Arm gate after locks.
    proxy.arm_gate_after_locks(true).unwrap();

    // 1. Opening a new GPU FD while gate is armed blocks until gate opens.
    let p_bg = Arc::clone(&proxy);
    let open_done = Arc::new(AtomicBool::new(false));
    let open_done_bg = Arc::clone(&open_done);
    let open_thread = thread::spawn(move || {
        p_bg.open_gpu(0, 0).unwrap();
        open_done_bg.store(true, Ordering::Release);
    });
    let t0 = Instant::now();
    while proxy.gate().held_waiter_count() == 0 {
        assert!(t0.elapsed() < Duration::from_secs(2));
        thread::yield_now();
    }
    assert!(!open_done.load(Ordering::Acquire));

    // 2. CheckpointHelper is DENIED for non-checkpoint ioctls (e.g. NV_ESC_RM_ALLOC or GET_ATTACHED_IDS).
    let alloc_root = NvRmAllocParams {
        h_root: 0x9000,
        h_object_parent: 0x9000,
        h_object_new: 0x9000,
        h_class: NV01_ROOT_CLIENT,
        ..Default::default()
    };
    mem.write_bytes(0xC0_0000, &alloc_root.encode()).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::CheckpointHelper,
            ctl.guest_fd,
            NV_ESC_RM_ALLOC,
            0xC0_0000,
            NvRmAllocParams::WIRE_LEN,
            &mem,
        ),
        Err(PassthroughError::IoctlDenied { .. })
    ));
    let attached_req = encode_rm_control(
        NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        &[0u8; NV_MAX_DEVICES * 4],
    );
    mem.write_bytes(0xC0_0100, &attached_req).unwrap();
    assert!(matches!(
        proxy.ioctl(
            IoctlCaller::CheckpointHelper,
            ctl.guest_fd,
            NV_ESC_RM_CONTROL,
            0xC0_0100,
            attached_req.len(),
            &mem,
        ),
        Err(PassthroughError::IoctlDenied { .. })
    ));

    // Release gate so background open completes cleanly.
    proxy.open_gate();
    open_thread.join().unwrap();
    assert!(open_done.load(Ordering::Acquire));

    // 3. Fenced state is sticky across open_gate() and arm_gate_after_locks(true)!
    proxy.trigger_lease_fence();
    assert_eq!(proxy.gate().state(), GateState::Fenced);
    proxy.open_gate();
    assert_eq!(
        proxy.gate().state(),
        GateState::Fenced,
        "open_gate() must NEVER overwrite sticky Fenced state"
    );
    assert_eq!(
        proxy.arm_gate_after_locks(true),
        Err(NvidiaError::Passthrough(PassthroughError::Fenced))
    );
    proxy.clear_lease_fence();
    assert_eq!(proxy.gate().state(), GateState::Open);
}
