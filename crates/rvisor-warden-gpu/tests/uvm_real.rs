#![forbid(unsafe_code)]

//! Real-layout `/dev/nvidia-uvm` ioctls the CUDA userspace issues, against a driver
//! stand-in: GPU UUIDs must be assigned ones, descriptors are the broker's.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::mem::offset_of;

use real_rm::{A, ASSIGNED, HOST_GPUS, Rig};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    UvmAllocSemaphorePoolParams, UvmCreateExternalRangeParams, UvmCreateRangeGroupParams,
    UvmGpuMappingAttributes, UvmMapDynamicParallelismRegionParams, UvmMapExternalAllocationParams,
    UvmRegisterChannelParams, UvmUnsetAccessedByParams,
};
use rvisor_warden_gpu::passthrough::PassthroughError;

fn uvm(rig: &Rig, cmd: u32, params: &[u8]) -> Result<i32, PassthroughError> {
    rig.put(A, params);
    rig.ioctl(&rig.uvm, u64::from(cmd), params.len())
}

#[test]
fn range_groups_and_external_ranges_pass() {
    let rig = Rig::new();
    for (cmd, len) in [
        (c::UVM_CREATE_RANGE_GROUP, UvmCreateRangeGroupParams::SIZE),
        (
            c::UVM_CREATE_EXTERNAL_RANGE,
            UvmCreateExternalRangeParams::SIZE,
        ),
    ] {
        let before = rig.dispatched();
        assert_eq!(uvm(&rig, cmd, &vec![0; len]), Ok(0), "cmd 0x{cmd:x}");
        assert_eq!(rig.dispatched(), before + 1);
    }
}

#[test]
fn uuid_bearing_ioctls_take_assigned_gpus_or_the_cpu_only() {
    let rig = Rig::new();
    type D = UvmMapDynamicParallelismRegionParams;
    let uuid = offset_of!(D, gpu_uuid);
    let mut p = vec![0u8; D::SIZE];
    p[uuid..uuid + 16].copy_from_slice(&ASSIGNED.uuid);
    assert_eq!(uvm(&rig, c::UVM_MAP_DYNAMIC_PARALLELISM_REGION, &p), Ok(0));
    assert_eq!(&rig.last_seen().block[uuid..uuid + 16], ASSIGNED.uuid);
    assert_eq!(&rig.get(A, D::SIZE)[uuid..uuid + 16], ASSIGNED.uuid);

    // UVM_MIGRATE_RANGE_GROUP names its destination by UUID too.
    use rvisor_warden_gpu::abi::structs::UvmMigrateRangeGroupParams as G;
    let dest = offset_of!(G, destination_uuid);
    let mut g = vec![0u8; G::SIZE];
    g[dest..dest + 16].copy_from_slice(&HOST_GPUS[0].uuid);
    let before = rig.dispatched();
    assert!(matches!(
        uvm(&rig, c::UVM_MIGRATE_RANGE_GROUP, &g),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));
    assert_eq!(rig.dispatched(), before);
    g[dest..dest + 16].copy_from_slice(&ASSIGNED.uuid);
    assert_eq!(uvm(&rig, c::UVM_MIGRATE_RANGE_GROUP, &g), Ok(0));

    let before = rig.dispatched();
    p[uuid..uuid + 16].copy_from_slice(&HOST_GPUS[0].uuid);
    assert!(matches!(
        uvm(&rig, c::UVM_MAP_DYNAMIC_PARALLELISM_REGION, &p),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));
    assert_eq!(rig.dispatched(), before);

    // The CPU's UUID passes; zero names nothing.
    type U = UvmUnsetAccessedByParams;
    let at = offset_of!(U, accessed_by_uuid);
    let mut p = vec![0u8; U::SIZE];
    assert!(uvm(&rig, c::UVM_UNSET_ACCESSED_BY, &p).is_err());
    p[at..at + 16].copy_from_slice(&c::NV_PROCESSOR_UUID_CPU_DEFAULT);
    assert_eq!(uvm(&rig, c::UVM_UNSET_ACCESSED_BY, &p), Ok(0));
    assert_eq!(
        rig.last_seen().block[at..at + 16],
        c::NV_PROCESSOR_UUID_CPU_DEFAULT
    );

    type S = UvmAllocSemaphorePoolParams;
    let count = offset_of!(S, gpu_attributes_count);
    let first = offset_of!(S, per_gpu_attributes) + offset_of!(UvmGpuMappingAttributes, gpu_uuid);
    let second = first + size_of::<UvmGpuMappingAttributes>();
    let mut p = vec![0u8; S::SIZE];
    p[count..count + 8].copy_from_slice(&2u64.to_le_bytes());
    p[first..first + 16].copy_from_slice(&ASSIGNED.uuid);
    p[second..second + 16].copy_from_slice(&HOST_GPUS[2].uuid);
    let before = rig.dispatched();
    assert!(uvm(&rig, c::UVM_ALLOC_SEMAPHORE_POOL, &p).is_err());
    p[second..second + 16].copy_from_slice(&ASSIGNED.uuid);
    p[count..count + 8].copy_from_slice(&10_000u64.to_le_bytes());
    assert!(uvm(&rig, c::UVM_ALLOC_SEMAPHORE_POOL, &p).is_err());
    assert_eq!(rig.dispatched(), before);
    p[count..count + 8].copy_from_slice(&2u64.to_le_bytes());
    assert_eq!(uvm(&rig, c::UVM_ALLOC_SEMAPHORE_POOL, &p), Ok(0));
}

#[test]
fn register_channel_and_map_external_name_the_broker_descriptor() {
    let rig = Rig::new();
    let ctl = rig.ctl.guest_fd.0 as i32;
    let broker = rig.ctl.broker_fd.0 as i32;

    type R = UvmRegisterChannelParams;
    let mut p = vec![0u8; R::SIZE];
    p[offset_of!(R, gpu_uuid)..][..16].copy_from_slice(&ASSIGNED.uuid);
    p[offset_of!(R, rm_ctrl_fd)..][..4].copy_from_slice(&ctl.to_le_bytes());
    assert_eq!(uvm(&rig, c::UVM_REGISTER_CHANNEL, &p), Ok(0));
    let seen = rig.last_seen().block;
    assert_eq!(seen[offset_of!(R, rm_ctrl_fd)..][..4], broker.to_le_bytes());
    assert_eq!(
        rig.get(A, R::SIZE)[offset_of!(R, rm_ctrl_fd)..][..4],
        ctl.to_le_bytes()
    );

    type M = UvmMapExternalAllocationParams;
    let mut p = vec![0u8; M::SIZE];
    let uuid = offset_of!(M, per_gpu_attributes) + offset_of!(UvmGpuMappingAttributes, gpu_uuid);
    p[uuid..uuid + 16].copy_from_slice(&ASSIGNED.uuid);
    p[offset_of!(M, gpu_attributes_count)..][..8].copy_from_slice(&1u64.to_le_bytes());
    p[offset_of!(M, rm_ctrl_fd)..][..4].copy_from_slice(&ctl.to_le_bytes());
    assert_eq!(uvm(&rig, c::UVM_MAP_EXTERNAL_ALLOCATION, &p), Ok(0));
    let seen = rig.last_seen().block;
    assert_eq!(seen[offset_of!(M, rm_ctrl_fd)..][..4], broker.to_le_bytes());
}

#[test]
fn unmap_memory_is_forwarded_at_its_exact_size() {
    use rvisor_warden_gpu::abi::structs::Nvos34Parameters;
    let rig = Rig::new();
    let size = Nvos34Parameters::SIZE;
    rig.put(A, &vec![0; size]);
    let req = real_rm::nv_iowr(c::NV_ESC_RM_UNMAP_MEMORY, size);
    assert_eq!(rig.ioctl(&rig.ctl, req, size), Ok(0));
    let before = rig.dispatched();
    let short = real_rm::nv_iowr(c::NV_ESC_RM_UNMAP_MEMORY, size - 8);
    assert!(rig.ioctl(&rig.ctl, short, size - 8).is_err());
    assert_eq!(rig.dispatched(), before);
}

/// What isolates the broker's own memory from GPU work: every UVM VA space is in
/// multi-process sharing mode, so the driver binds no mm to it
/// (`uvm_va_space_mm_enabled`) and pageable memory access is off
/// (`uvm_va_space_pageable_mem_access_supported`).
#[test]
fn every_uvm_va_space_is_in_sharing_mode_so_no_mm_is_bound() {
    use rvisor_warden_gpu::abi::structs::{UvmInitializeParams, UvmMmInitializeParams};
    use rvisor_warden_gpu::nvidia::UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE as SHARING;
    let rig = Rig::new();
    let flags_at = offset_of!(UvmInitializeParams, flags);
    for flags in [0u64, !SHARING] {
        let mut p = vec![0u8; UvmInitializeParams::SIZE];
        p[flags_at..flags_at + 8].copy_from_slice(&flags.to_le_bytes());
        uvm(&rig, c::UVM_INITIALIZE, &p).unwrap();
        let seen = rig.last_seen().block;
        let sent = u64::from_le_bytes(seen[flags_at..flags_at + 8].try_into().unwrap());
        assert_ne!(sent & SHARING, 0, "guest flags 0x{flags:x}");
        // The guest reads back what it asked for.
        assert_eq!(rig.get(A, 8), flags.to_le_bytes());
    }

    // UVM_MM_INITIALIZE names a UVM descriptor of this proxy, whose VA space it opened.
    let before = rig.dispatched();
    let fd_at = offset_of!(UvmMmInitializeParams, uvm_fd);
    for fd in [rig.ctl.guest_fd.0 as i32, 4242] {
        let mut p = vec![0u8; UvmMmInitializeParams::SIZE];
        p[fd_at..fd_at + 4].copy_from_slice(&fd.to_le_bytes());
        assert!(uvm(&rig, c::UVM_MM_INITIALIZE, &p).is_err());
    }
    assert_eq!(rig.dispatched(), before);
}

/// Every UVM ioctl the tables mark as naming a GPU by UUID, at every driver version, has a
/// UUID layout here: none falls back to a refusal for want of one, none is forwarded raw.
#[test]
fn every_uuid_bearing_uvm_ioctl_of_every_version_has_its_uuids_checked() {
    use rvisor_warden_gpu::abi::{HandlerKind, IoctlKind};
    use rvisor_warden_gpu::passthrough::CapabilityMask;
    let mut seen = 0;
    for v in [
        "550.54.15",
        "570.133.07",
        "580.196.11",
        "595.112.13",
        "615.78.08",
        "620.70.10",
    ] {
        let rig = Rig::with(
            CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::VIDEO),
            v,
        );
        let abi = rig.proxy.driver_abi().unwrap();
        for spec in abi.all_uvm_ioctls() {
            if spec.kind != IoctlKind::Custom(HandlerKind::UvmHasUuid) {
                continue;
            }
            seen += 1;
            // An unassigned GPU's UUID in every 16-byte slot.
            let len = spec.max_payload as usize;
            let mut p = vec![0u8; len];
            for chunk in p.chunks_mut(16) {
                chunk.fill(0x55);
            }
            let before = rig.dispatched();
            let r = uvm(&rig, spec.cmd, &p);
            assert!(
                matches!(r, Err(PassthroughError::DeviceNotAssigned(_)))
                    || matches!(&r, Err(PassthroughError::ValidationFailed(m)) if m.contains("GPUs >")),
                "{v} {}: {r:?}",
                spec.name()
            );
            assert_eq!(rig.dispatched(), before, "{v} {}", spec.name());
        }
    }
    assert!(seen >= 6 * 12, "{seen}");
}
