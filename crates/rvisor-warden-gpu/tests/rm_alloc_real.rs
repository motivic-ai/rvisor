#![forbid(unsafe_code)]

//! Real-layout `NV_ESC_RM_ALLOC` / `NV_ESC_RM_FREE` against a driver stand-in that
//! speaks the real layouts: what reaches the driver, what the guest gets back, and
//! what the object tree records.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::mem::offset_of;
use std::sync::atomic::Ordering;

use real_rm::{A, ARENA_BASE, B, C, Rig, leaks_broker_address, nv_iowr, u64_at};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    NvChannelGroupAllocationParameters, NvMemoryAllocationParams,
    NvVaspaceAllocationParametersV580, Nvos21Parameters, Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{ClassId, NvHandle, NvP64};
use rvisor_warden_gpu::nvidia::DeniedCall;
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::PassthroughError;

const DEVICE: u32 = 0xD1;
const PARAMS_OFF: usize = offset_of!(Nvos64Parameters, p_alloc_parms);

fn kind_of(rig: &Rig, client: u32, object: u32) -> Option<RmObjectKind> {
    rig.proxy.with_object_tree(|t| {
        t.get(RmClientHandle(client), RmObjectHandle(object))
            .map(|n| n.kind)
    })
}

/// A client with a device the tree already knows (device allocation has its own test).
fn client_with_device(rig: &Rig) -> u32 {
    let client = rig.client();
    rig.proxy.with_object_tree_mut(|t| {
        t.alloc_object(
            RmClientHandle(client),
            RmObjectHandle(client),
            RmObjectHandle(DEVICE),
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
    });
    client
}

#[test]
fn root_client_takes_the_handle_the_driver_chose() {
    let rig = Rig::new();
    // The real userspace asks for class 0 with every handle zero.
    let a = rig.alloc(0, 0, 0, 0, Some(&[0; 4]));
    let client = a.handle();
    assert_ne!(client, 0);
    assert_eq!(a.out.h_class, c::NV01_ROOT_CLIENT.raw());
    assert_eq!(a.out.p_alloc_parms.0, B, "guest pointer is restored");
    assert_eq!(
        kind_of(&rig, client, client),
        Some(RmObjectKind::RootClient)
    );

    let seen = rig.last_seen().block;
    assert_eq!(u64_at(&seen, PARAMS_OFF), ARENA_BASE + 64);
    assert!(!leaks_broker_address(&rig.get(A, 48)));
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);

    // NVOS21 is the same call without `pRightsRequested`.
    let p = Nvos21Parameters {
        h_class: c::NV01_ROOT_CLIENT.raw(),
        ..Default::default()
    };
    rig.put(A, &p.to_bytes());
    assert_eq!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, 32), 32),
        Ok(0)
    );
    let out = Nvos21Parameters::from_bytes(&rig.get(A, 32)).unwrap();
    assert_eq!(
        kind_of(&rig, out.h_object_new.0, out.h_object_new.0),
        Some(RmObjectKind::RootClient)
    );
}

#[test]
fn class_parameters_are_staged_at_the_table_size_and_dependencies_tracked() {
    let rig = Rig::new();
    let client = client_with_device(&rig);

    let vaspace = rig
        .alloc(
            client,
            DEVICE,
            0x5001,
            c::FERMI_VASPACE_A.raw(),
            Some(&[0; NvVaspaceAllocationParametersV580::SIZE]),
        )
        .handle();
    assert_eq!(
        kind_of(&rig, client, vaspace),
        Some(RmObjectKind::ComputeContext)
    );

    // `paramsSize` is whatever the guest says; the driver gets the class's struct.
    let group = NvChannelGroupAllocationParameters {
        h_va_space: NvHandle(vaspace),
        ..Default::default()
    };
    let p = Nvos64Parameters {
        h_root: NvHandle(client),
        h_object_parent: NvHandle(DEVICE),
        h_object_new: NvHandle(0x5002),
        h_class: c::KEPLER_CHANNEL_GROUP_A.raw(),
        p_alloc_parms: NvP64(B),
        p_rights_requested: NvP64(C),
        params_size: 0x7777,
        ..Default::default()
    };
    rig.put(A, &p.to_bytes());
    rig.put(B, &group.to_bytes());
    rig.put(C, &0x3u32.to_le_bytes());
    assert_eq!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, 48), 48),
        Ok(0)
    );
    let seen = rig.last_seen().block;
    let params_at = (u64_at(&seen, PARAMS_OFF) - ARENA_BASE) as usize;
    let rights_at =
        (u64_at(&seen, offset_of!(Nvos64Parameters, p_rights_requested)) - ARENA_BASE) as usize;
    assert_eq!(&seen[params_at..params_at + 20], group.to_bytes());
    assert_eq!(&seen[rights_at..rights_at + 4], 0x3u32.to_le_bytes());
    let out = Nvos64Parameters::from_bytes(&rig.get(A, 48)).unwrap();
    assert_eq!((out.p_alloc_parms.0, out.p_rights_requested.0), (B, C));
    assert_eq!(rig.driver().stray_pointers.load(Ordering::Relaxed), 0);

    // Freeing the address space takes the channel group that depends on it.
    assert_eq!(rig.free(client, vaspace), (Ok(0), 0));
    assert_eq!(kind_of(&rig, client, vaspace), None);
    assert_eq!(kind_of(&rig, client, 0x5002), None);
}

#[test]
fn class_without_parameters_never_carries_the_guest_pointer() {
    let rig = Rig::new();
    let client = client_with_device(&rig);
    let p = Nvos64Parameters {
        h_root: NvHandle(client),
        h_object_parent: NvHandle(DEVICE),
        h_object_new: NvHandle(0x5003),
        h_class: c::TURING_USERMODE_A.raw(),
        p_alloc_parms: NvP64(0x7fff_dead_b000),
        ..Default::default()
    };
    rig.put(A, &p.to_bytes());
    assert_eq!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC, 48), 48),
        Ok(0)
    );
    assert_eq!(u64_at(&rig.last_seen().block, PARAMS_OFF), 0);
    assert_eq!(u64_at(&rig.get(A, 48), PARAMS_OFF), 0x7fff_dead_b000);
    assert_eq!(
        kind_of(&rig, client, 0x5003),
        Some(RmObjectKind::ComputeContext)
    );
}

#[test]
fn memory_classes_count_video_memory_only() {
    let rig = Rig::new();
    let client = client_with_device(&rig);
    let params = NvMemoryAllocationParams {
        size: 2 << 20,
        ..Default::default()
    }
    .to_bytes();
    for (new, class, bytes) in [
        (0x6001, c::NV01_MEMORY_LOCAL_USER, 2 << 20),
        (0x6002, c::NV01_MEMORY_SYSTEM, 0),
        (0x6003, c::NV50_MEMORY_VIRTUAL, 0),
    ] {
        let a = rig.alloc(client, DEVICE, new, class.raw(), Some(&params));
        assert_eq!(a.handle(), new);
        assert_eq!(
            kind_of(&rig, client, new),
            Some(RmObjectKind::DeviceMemory { bytes })
        );
    }
    assert_eq!(rig.proxy.total_device_vram_bytes(), 2 << 20);
    assert_eq!(rig.free(client, 0x6001), (Ok(0), 0));
    assert_eq!(rig.proxy.total_device_vram_bytes(), 0);
}

#[test]
fn device_needs_an_assigned_gpu_whose_host_instance_the_driver_reported() {
    let rig = Rig::new();
    let client = rig.client();
    let before = rig.dispatched();
    let dev = |id: u32| {
        let mut p = vec![0u8; 56];
        p[..4].copy_from_slice(&id.to_le_bytes());
        p
    };
    // Virtual GPU 0 before any id query, a GPU that is not assigned, and no parameters
    // (which the driver reads as host device 0).
    for params in [Some(dev(0)), Some(dev(1)), None] {
        let a = rig.alloc(
            client,
            client,
            0x80,
            c::NV01_DEVICE_0.raw(),
            params.as_deref(),
        );
        assert!(a.ret.is_err(), "{:?}", a.ret);
    }
    assert_eq!(rig.dispatched(), before);
    assert!(rig.driver().devices.lock().unwrap().is_empty());
}

#[test]
fn unknown_clients_parents_and_classes_never_reach_the_driver() {
    let rig = Rig::new();
    let client = client_with_device(&rig);
    let before = rig.dispatched();
    let abi = rig.proxy.driver_abi().unwrap();
    assert!(abi.rm_alloc(ClassId::new(0xC639)).is_none());
    // Refused the way gVisor refuses them: return 0 and the driver's status.
    for (root, class, status) in [
        (0xDEAD, c::TURING_USERMODE_A.raw(), c::NV_ERR_INVALID_CLIENT),
        (client, 0xC639, c::NV_ERR_INVALID_CLASS),
        (
            client,
            c::NV_MEMORY_MULTICAST_FABRIC.raw(),
            c::NV_ERR_INVALID_CLASS,
        ),
        // A graphics class without the graphics capability.
        (client, c::TURING_A.raw(), c::NV_ERR_INVALID_CLASS),
    ] {
        let a = rig.alloc(root, DEVICE, 0x7001, class, None);
        assert_eq!((a.ret, a.out.status), (Ok(0), status), "class 0x{class:x}");
    }
    let a = rig.alloc(client, 0x4444, 0x7001, c::TURING_USERMODE_A.raw(), None);
    assert!(a.ret.is_err(), "{:?}", a.ret);
    assert!(
        rig.proxy
            .denied_calls()
            .contains(&(DeniedCall::Alloc(0xC639), 1))
    );
    // `_IOC_SIZE` and the block length must be one of the two real sizes.
    for (req, len) in [
        (nv_iowr(c::NV_ESC_RM_ALLOC, 48), 32),
        (nv_iowr(c::NV_ESC_RM_ALLOC, 32), 48),
    ] {
        assert!(matches!(
            rig.ioctl(&rig.ctl, req, len),
            Err(PassthroughError::ValidationFailed(_))
        ));
    }
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn free_follows_the_driver_and_a_failed_call_copies_nothing_out() {
    let rig = Rig::new();
    let client = client_with_device(&rig);
    let child = rig
        .alloc(client, DEVICE, 0, c::TURING_USERMODE_A.raw(), None)
        .handle();

    // A handle the proxy never saw allocated: the driver decides.
    assert_eq!(rig.free(client, 0x5C00_0001), (Ok(0), 0));
    assert!(kind_of(&rig, client, child).is_some());

    // A driver status leaves the tree alone; an ioctl error leaves guest memory alone.
    rig.hook(|req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_FREE).then(|| {
            buf[12..16].copy_from_slice(&0x57u32.to_le_bytes());
            0
        })
    });
    assert_eq!(rig.free(client, child), (Ok(0), 0x57));
    assert!(kind_of(&rig, client, child).is_some());
    rig.hook(|_, buf| {
        buf.fill(0xEE);
        Some(-5)
    });
    assert_eq!(rig.free(client, child), (Ok(-5), 0));
    let a = rig.alloc(client, DEVICE, 0x7002, c::TURING_USERMODE_A.raw(), None);
    assert_eq!(
        (a.ret, a.out.status, a.out.h_object_new.0),
        (Ok(-5), 0, 0x7002)
    );
    assert_eq!(kind_of(&rig, client, 0x7002), None);

    // Freeing the client frees everything under it; a second free names no client.
    rig.hook(|_, _| None);
    assert_eq!(rig.free(client, client), (Ok(0), 0));
    assert_eq!(kind_of(&rig, client, client), None);
    assert_eq!(kind_of(&rig, client, child), None);
    let before = rig.dispatched();
    assert!(rig.free(client, client).0.is_err());
    assert_eq!(rig.dispatched(), before);
}

#[test]
fn device_share_and_target_clients_must_be_this_guests() {
    let rig = Rig::new();
    let client = rig.client();
    // The host instance is known once GET_ID_INFO_V2 ran.
    let mut q = vec![0u8; 32];
    q[..4].copy_from_slice(&rig.virtual_gpu_id().to_le_bytes());
    rig.control(client, client, c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2, &q)
        .ok();
    use rvisor_warden_gpu::abi::structs::Nv0080AllocParameters;
    let before = rig.dispatched();
    for (share, target) in [(0xBAD0, 0), (0, 0xBAD1)] {
        let p = Nv0080AllocParameters {
            h_client_share: NvHandle(share),
            h_target_client: NvHandle(target),
            ..Default::default()
        };
        let a = rig.alloc(
            client,
            client,
            0xD0,
            c::NV01_DEVICE_0.raw(),
            Some(&p.to_bytes()),
        );
        assert!(a.ret.is_err(), "{:?}", a.ret);
    }
    assert_eq!(rig.dispatched(), before);
    let p = Nv0080AllocParameters {
        h_client_share: NvHandle(client),
        ..Default::default()
    };
    let a = rig.alloc(
        client,
        client,
        0xD0,
        c::NV01_DEVICE_0.raw(),
        Some(&p.to_bytes()),
    );
    assert_eq!(a.handle(), 0xD0);
}

#[test]
fn a_mapping_fd_keeps_its_first_context_with_the_drivers_length() {
    use rvisor_warden_gpu::abi::structs::{
        NvIoctlNvos02ParametersWithFd, NvIoctlNvos33ParametersWithFd, Nvos02Parameters,
        Nvos33Parameters,
    };
    let rig = Rig::new();
    let client = client_with_device(&rig);
    let map_fd = rig.proxy.open_gpu(0, 2).unwrap();
    let map = |len: u64| {
        let p = NvIoctlNvos33ParametersWithFd {
            params: Nvos33Parameters {
                h_client: NvHandle(client),
                h_device: NvHandle(DEVICE),
                length: len,
                ..Default::default()
            },
            fd: map_fd.guest_fd.0 as i32,
        };
        rig.put(A, &p.to_bytes());
        let n = NvIoctlNvos33ParametersWithFd::SIZE;
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_MAP_MEMORY, n), n)
    };
    // A driver status leaves no context; the next call may take the fd.
    rig.hook(|req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_MAP_MEMORY).then(|| {
            let st = offset_of!(Nvos33Parameters, status);
            buf[st..st + 4].copy_from_slice(&0x1Fu32.to_le_bytes());
            0
        })
    });
    assert_eq!(map(0x1000), Ok(0));
    assert_eq!(rig.proxy.mmap_length(map_fd.guest_fd), None);
    rig.hook(|_, _| None);
    assert_eq!(map(0x2000), Ok(0));
    assert_eq!(rig.proxy.mmap_length(map_fd.guest_fd), Some(0x2000));
    // The first context stays.
    let before = rig.dispatched();
    assert!(map(0x3000).is_err());
    assert_eq!(rig.dispatched(), before);
    assert_eq!(rig.proxy.mmap_length(map_fd.guest_fd), Some(0x2000));

    // A system-memory allocation to map now takes the length the driver answers.
    let fd2 = rig.proxy.open_gpu(0, 2).unwrap();
    rig.hook(|req, buf| {
        ((req & 0xFF) as u32 == c::NV_ESC_RM_ALLOC_MEMORY).then(|| {
            let limit = offset_of!(Nvos02Parameters, limit);
            buf[limit..limit + 8].copy_from_slice(&0x1FFFu64.to_le_bytes());
            0
        })
    });
    let p = NvIoctlNvos02ParametersWithFd {
        params: Nvos02Parameters {
            h_root: NvHandle(client),
            h_object_parent: NvHandle(DEVICE),
            h_object_new: NvHandle(0x3E01),
            h_class: c::NV01_MEMORY_SYSTEM.raw(),
            limit: 0xFFF,
            ..Default::default()
        },
        fd: fd2.guest_fd.0 as i32,
    };
    rig.put(A, &p.to_bytes());
    let n = NvIoctlNvos02ParametersWithFd::SIZE;
    assert_eq!(
        rig.ioctl(&rig.ctl, nv_iowr(c::NV_ESC_RM_ALLOC_MEMORY, n), n),
        Ok(0)
    );
    assert_eq!(rig.proxy.mmap_length(fd2.guest_fd), Some(0x2000));
}

#[test]
fn an_os_event_hangs_only_on_this_guests_clients() {
    use rvisor_warden_gpu::abi::structs::Nv0005AllocParameters;
    let rig = Rig::new();
    let client = client_with_device(&rig);
    let event_fd = rig.proxy.open_ctl(2).unwrap();
    let ev = |parent_client: u32| {
        let p = Nv0005AllocParameters {
            h_parent_client: NvHandle(parent_client),
            data: NvP64(u64::from(event_fd.guest_fd.0)),
            ..Default::default()
        };
        rig.alloc(
            client,
            DEVICE,
            0xE1,
            c::NV01_EVENT_OS_EVENT.raw(),
            Some(&p.to_bytes()),
        )
    };
    let before = rig.dispatched();
    assert!(ev(0xBAD0).ret.is_err());
    assert_eq!(rig.dispatched(), before);
    assert_eq!(ev(client).handle(), 0xE1);
}
