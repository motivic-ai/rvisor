#![forbid(unsafe_code)]

//! Unit, fail-closed validation, real-broker, and live NVIDIA RTX hardware tests
//! for zero-downtime blue-green [`NvidiaProxy`] handover (`export_upgrade_state` /
//! `from_upgrade_state` + `AttachStandby -> CommitActive -> Detach`).

#[path = "support/real_rm.rs"]
mod real_rm;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::time::Duration;

use real_rm::{A, ASSIGNED, B, DRIVER_VERSION, FakeRm, MEM_BASE, MEM_LEN, nv_iowr};
use rvisor_kernel_core::{ExtentRun, GuestRange, Prot, RegionId};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuGetAttachedIdsParams, Nv0000CtrlGpuGetIdInfoV2Params, Nv0080AllocParameters,
    NvIoctlNvos02ParametersWithFd, NvIoctlNvos33ParametersWithFd, Nvos00Parameters,
    Nvos02Parameters, Nvos54Parameters, Nvos55Parameters, Nvos64Parameters, UvmInitializeParams,
};
use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion, NvHandle, NvP64};
use rvisor_warden_gpu::nvidia::{
    GpuUuid, HostGpuConfig, IoctlCaller, MigSliceAssignment, NV_MAX_DEVICES, NV01_ROOT_CLIENT,
    NvidiaProxy, NvidiaUpgradeState, OsDescPinUpgradeEntry, PciLocation, VIRTUAL_GPU_ID_BASE,
};
use rvisor_warden_gpu::object_tree::{
    RmClientHandle, RmObjectHandle, RmObjectKind, RmObjectSnapshotEntry,
};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, BrokerFdId, BrokerRole, BrokerTransport, CapabilityMask, GuestFd,
    GuestMemory, GuestPin, PassthroughError, PassthroughFd, TransientMapId, TransientMapping,
    VirtualDeviceKind, identity_fd_table,
};
use rvisor_warden_gpu::pinned::{AddressSpaceId, PinId, PinnedExtent};

/// Shared wrapper around `Arc<FakeRm>` so Warden A and Warden B talk to the
/// exact same simulated broker/driver instance during in-process handover tests.
#[derive(Clone)]
struct SharedFakeRm(Arc<FakeRm>);

impl BrokerTransport for SharedFakeRm {
    fn open_device(&self, host_path: &str, flags: u32) -> Result<BrokerFdId, PassthroughError> {
        self.0.open_device(host_path, flags)
    }
    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.0.close_fd(fd)
    }
    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        self.0.ioctl(fd, request, arena_offset, param_buf)
    }
    fn import_fd(&self, local_fd_token: u32) -> Result<BrokerFdId, PassthroughError> {
        self.0.import_fd(local_fd_token)
    }
    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.0.export_fd(fd)
    }
    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        self.0.map_transient(extent, prot)
    }
    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.0.unmap_transient(id)
    }
    fn arm_poll(&self, fd: BrokerFdId, events: u32) -> Result<(), PassthroughError> {
        self.0.arm_poll(fd, events)
    }
    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.0.take_poll_latch(fd)
    }
    fn arena_base(&self) -> u64 {
        self.0.arena_base()
    }
    fn arena_capacity(&self) -> usize {
        self.0.arena_capacity()
    }
}

const PIN_VA: u64 = MEM_BASE + 0x1_0000;

struct PinnedGuestMem {
    inner: AtomicGuestMemory,
    extent: ExtentRun,
    live_pins: Arc<AtomicI32>,
}

impl PinnedGuestMem {
    fn new(region: RegionId, offset: u64, len: u64) -> Self {
        Self {
            inner: AtomicGuestMemory::new(MEM_BASE, MEM_LEN),
            extent: ExtentRun {
                region,
                offset,
                len,
            },
            live_pins: Arc::new(AtomicI32::new(0)),
        }
    }
}

impl GuestMemory for PinnedGuestMem {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
        self.inner.read_bytes(addr, buf)
    }
    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
        self.inner.write_bytes(addr, data)
    }
    fn pin_backing(&self, addr: u64, len: u64, _write: bool) -> Result<GuestPin, PassthroughError> {
        if addr < PIN_VA || addr + len > PIN_VA + self.extent.len {
            return Err(PassthroughError::InvalidArgument(
                "range outside pinned extent".into(),
            ));
        }
        let extent = ExtentRun {
            region: self.extent.region,
            offset: self.extent.offset + (addr - PIN_VA),
            len,
        };
        self.live_pins.fetch_add(1, Ordering::SeqCst);
        let pins = self.live_pins.clone();
        Ok(GuestPin::new(extent, AddressSpaceId(9), move || {
            pins.fetch_sub(1, Ordering::SeqCst);
        }))
    }
}

fn assigned_host_config() -> HostGpuConfig {
    HostGpuConfig {
        host_minor: ASSIGNED.minor,
        host_gpu_id: ASSIGNED.gpu_id,
        pci_domain: 0,
        pci_bus: 0x3b,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10de,
        pci_device_id: 0x2b85,
        model_name: "RTX-Test".into(),
        driver_version: DRIVER_VERSION.into(),
        uuid: GpuUuid(ASSIGNED.uuid),
        total_vram_bytes: 32 << 30,
        mig_slice: Some(MigSliceAssignment {
            gi_id: 2,
            ci_id: 1,
            gi_cap_minor: 10,
            ci_cap_minor: 11,
            slice_profile: "1g.10gb".into(),
            mig_uuid: GpuUuid([0xCC; 16]),
            memory_bytes: 10 << 30,
        }),
        guest_uuid: Some(GpuUuid([0x77; 16])),
        guest_pci: Some(PciLocation {
            domain: 0,
            bus: 1,
            slot: 2,
            function: 0,
        }),
    }
}

fn alloc_root_client<B: BrokerTransport>(
    proxy: &NvidiaProxy<B>,
    fd: GuestFd,
    mem: &impl GuestMemory,
) -> u32 {
    let p = Nvos64Parameters {
        h_root: NvHandle(0),
        h_object_parent: NvHandle(0),
        h_object_new: NvHandle(0),
        h_class: NV01_ROOT_CLIENT,
        p_alloc_parms: NvP64(0),
        p_rights_requested: NvP64(0),
        params_size: 0,
        flags: 0,
        status: 0,
    };
    mem.write_bytes(A, &p.to_bytes()).unwrap();
    let req = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);
    let ret = proxy
        .ioctl(IoctlCaller::Guest, fd, req, A, Nvos64Parameters::SIZE, mem)
        .unwrap();
    assert_eq!(ret, 0);
    let mut out = vec![0u8; Nvos64Parameters::SIZE];
    mem.read_bytes(A, &mut out).unwrap();
    let reply = Nvos64Parameters::from_bytes(&out).unwrap();
    assert_eq!(reply.status, 0);
    reply.h_object_new.0
}

fn rm_control_get_attached_ids<B: BrokerTransport>(
    proxy: &NvidiaProxy<B>,
    fd: GuestFd,
    client: u32,
    mem: &impl GuestMemory,
) -> Nv0000CtrlGpuGetAttachedIdsParams {
    let inner = Nv0000CtrlGpuGetAttachedIdsParams { gpu_ids: [0; 32] };
    mem.write_bytes(B, &inner.to_bytes()).unwrap();
    let ctrl = Nvos54Parameters {
        h_client: NvHandle(client),
        h_object: NvHandle(client),
        cmd: c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        flags: 0,
        params: NvP64(B),
        params_size: Nv0000CtrlGpuGetAttachedIdsParams::SIZE as u32,
        status: 0,
    };
    mem.write_bytes(A, &ctrl.to_bytes()).unwrap();
    let req = nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    let ret = proxy
        .ioctl(IoctlCaller::Guest, fd, req, A, Nvos54Parameters::SIZE, mem)
        .unwrap();
    assert_eq!(ret, 0);
    let mut out = vec![0u8; Nvos54Parameters::SIZE];
    mem.read_bytes(A, &mut out).unwrap();
    let reply = Nvos54Parameters::from_bytes(&out).unwrap();
    assert_eq!(reply.status, 0);
    let mut body = vec![0u8; Nv0000CtrlGpuGetAttachedIdsParams::SIZE];
    mem.read_bytes(B, &mut body).unwrap();
    Nv0000CtrlGpuGetAttachedIdsParams::from_bytes(&body).unwrap()
}

#[test]
fn upgrade_state_wire_roundtrip_and_full_nvidia_handover_with_os_desc_and_dup() {
    let driver = Arc::new(FakeRm::new());
    let proxy_a = NvidiaProxy::with_driver_version_str(
        SharedFakeRm(driver.clone()),
        vec![assigned_host_config()],
        CapabilityMask::DEFAULT_COMPUTE,
        DRIVER_VERSION,
        false,
    )
    .unwrap();
    let mem = PinnedGuestMem::new(RegionId(7), 0x2000, 0x8000);

    // Open ctl1, ctl2, gpu0, uvm under Warden A.
    let ctl1 = proxy_a.open_ctl(0).unwrap();
    let ctl2 = proxy_a.open_ctl(0).unwrap();
    let gpu0 = proxy_a.open_gpu(0, 0).unwrap();
    let uvm = proxy_a.open_uvm(0).unwrap();

    // Allocate two root clients (c1 on ctl1, c2 on ctl2) + device on c1.
    let c1 = alloc_root_client(&proxy_a, ctl1.guest_fd, &mem);
    let c2 = alloc_root_client(&proxy_a, ctl2.guest_fd, &mem);

    // Query GET_ID_INFO_V2 so `device_instances` is populated.
    let id_v2 = Nv0000CtrlGpuGetIdInfoV2Params {
        gpu_id: VIRTUAL_GPU_ID_BASE,
        gpu_flags: 0,
        device_instance: 0,
        sub_device_instance: 0,
        sli_status: 0,
        board_id: 0,
        gpu_instance: 0,
        numa_id: 0,
    };
    mem.write_bytes(B, &id_v2.to_bytes()).unwrap();
    let ctrl_id = Nvos54Parameters {
        h_client: NvHandle(c1),
        h_object: NvHandle(c1),
        cmd: c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        flags: 0,
        params: NvP64(B),
        params_size: Nv0000CtrlGpuGetIdInfoV2Params::SIZE as u32,
        status: 0,
    };
    mem.write_bytes(A, &ctrl_id.to_bytes()).unwrap();
    proxy_a
        .ioctl(
            IoctlCaller::Guest,
            ctl1.guest_fd,
            nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE),
            A,
            Nvos54Parameters::SIZE,
            &mem,
        )
        .unwrap();

    // Allocate NV01_DEVICE_0 under c1, plus an OS-descriptor memory object on c1.
    let dev_params = Nv0080AllocParameters {
        device_id: 0,
        h_client_share: NvHandle(0),
        h_target_client: NvHandle(0),
        h_target_device: NvHandle(0),
        flags: 0,
        va_space_size: 0,
        va_start_internal: 0,
        va_limit_internal: 0,
        va_mode: 0,
    };
    mem.write_bytes(B, &dev_params.to_bytes()).unwrap();
    let dev_alloc = Nvos64Parameters {
        h_root: NvHandle(c1),
        h_object_parent: NvHandle(c1),
        h_object_new: NvHandle(0xD1),
        h_class: c::NV01_DEVICE_0.raw(),
        p_alloc_parms: NvP64(B),
        p_rights_requested: NvP64(0),
        params_size: Nv0080AllocParameters::SIZE as u32,
        flags: 0,
        status: 0,
    };
    mem.write_bytes(A, &dev_alloc.to_bytes()).unwrap();
    proxy_a
        .ioctl(
            IoctlCaller::Guest,
            ctl1.guest_fd,
            nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
            A,
            Nvos64Parameters::SIZE,
            &mem,
        )
        .unwrap();

    // Allocate OS-descriptor memory object on c1 (creates a pinned extent + broker transient map).
    let os_desc = NvIoctlNvos02ParametersWithFd {
        params: Nvos02Parameters {
            h_root: NvHandle(c1),
            h_object_parent: NvHandle(0xD1),
            h_object_new: NvHandle(0x7101),
            h_class: c::NV01_MEMORY_SYSTEM_OS_DESCRIPTOR,
            flags: 0,
            p_memory: NvP64(PIN_VA),
            limit: 0x2FFF,
            status: 0,
        },
        fd: -1,
    };
    mem.write_bytes(A, &os_desc.to_bytes()).unwrap();
    proxy_a
        .ioctl(
            IoctlCaller::Guest,
            ctl1.guest_fd,
            nv_iowr(
                c::NV_ESC_RM_ALLOC_MEMORY,
                NvIoctlNvos02ParametersWithFd::SIZE,
            ),
            A,
            NvIoctlNvos02ParametersWithFd::SIZE,
            &mem,
        )
        .unwrap();
    assert_eq!(proxy_a.os_descriptor_mappings(), 1);
    assert_eq!(driver.maps.lock().unwrap().len(), 1);
    assert_eq!(mem.live_pins.load(Ordering::SeqCst), 1);

    // Duplicate the OS-descriptor object into c2 (on ctl2), then close ctl1!
    // This verifies a duplicated OS descriptor outliving its original allocating FD
    // survives blue-green handover intact.
    let dup = Nvos55Parameters {
        h_client: NvHandle(c2),
        h_parent: NvHandle(c2),
        h_object: NvHandle(0x7202),
        h_client_src: NvHandle(c1),
        h_object_src: NvHandle(0x7101),
        flags: 0,
        status: 0,
    };
    mem.write_bytes(A, &dup.to_bytes()).unwrap();
    proxy_a
        .ioctl(
            IoctlCaller::Guest,
            ctl2.guest_fd,
            nv_iowr(c::NV_ESC_RM_DUP_OBJECT, Nvos55Parameters::SIZE),
            A,
            Nvos55Parameters::SIZE,
            &mem,
        )
        .unwrap();

    // Ready `gpu0` for mmap (`RM_MAP_MEMORY`) so `mmap_contexts` is populated.
    let map_mem = NvIoctlNvos33ParametersWithFd {
        params: rvisor_warden_gpu::abi::structs::Nvos33Parameters {
            h_client: NvHandle(c2),
            h_device: NvHandle(c2),
            h_memory: NvHandle(0x7202),
            offset: 0,
            length: 0x3000,
            p_linear_address: NvP64(0),
            status: 0,
            flags: 0,
        },
        fd: gpu0.guest_fd.0 as i32,
    };
    mem.write_bytes(A, &map_mem.to_bytes()).unwrap();
    proxy_a
        .ioctl_with_fds(
            IoctlCaller::Guest,
            ctl2.guest_fd,
            nv_iowr(c::NV_ESC_RM_MAP_MEMORY, NvIoctlNvos33ParametersWithFd::SIZE),
            A,
            NvIoctlNvos33ParametersWithFd::SIZE,
            &mem,
            &identity_fd_table,
        )
        .unwrap();
    assert_eq!(proxy_a.mmap_length(gpu0.guest_fd), Some(0x3000));

    // Close ctl1 (frees c1 and its original 0x7101 handle, while c2's duplicate 0x7202 keeps the pin alive!).
    proxy_a.close_fd(ctl1.guest_fd).unwrap();
    assert_eq!(proxy_a.os_descriptor_mappings(), 1);
    assert_eq!(driver.maps.lock().unwrap().len(), 1);

    // Initialize UVM (forces MULTI_PROCESS_SHARING_MODE and records `uvm_sharing_added`).
    let uvm_init = UvmInitializeParams {
        flags: 0,
        rm_status: 0,
    };
    mem.write_bytes(A, &uvm_init.to_bytes()).unwrap();
    proxy_a
        .ioctl(
            IoctlCaller::Guest,
            uvm.guest_fd,
            u64::from(c::UVM_INITIALIZE),
            A,
            UvmInitializeParams::SIZE,
            &mem,
        )
        .unwrap();

    // --- BLUE-GREEN HANDOVER: Warden A -> Wire -> Warden B (Standby -> CommitActive) ---
    let exported = proxy_a
        .quiesce_and_export_upgrade_state(Duration::from_secs(1))
        .unwrap();
    assert_eq!(exported.open_fds.len(), 3); // ctl2, gpu0, uvm
    assert_eq!(exported.os_desc_pins.len(), 1);
    assert_eq!(exported.os_desc_pins[0].owners, vec![(c2, 0x7202)]);
    assert!(exported.uvm_initialized_with_sharing);
    assert_eq!(exported.uvm_sharing_added, vec![uvm.guest_fd]);
    assert_eq!(exported.mmap_contexts.get(&gpu0.guest_fd), Some(&0x3000));

    // Warden A is now fenced and rejects new ioctls!
    assert!(matches!(proxy_a.open_ctl(0), Err(PassthroughError::Fenced)));

    // Encode to binary wire format and decode cleanly.
    let wire = exported.encode().unwrap();
    let decoded = NvidiaUpgradeState::decode(&wire).unwrap();
    assert_eq!(decoded, exported);

    // Reconstruct Warden B as Standby, verifying `reattach_pin` runs for the live OS-descriptor pin.
    let reattached = Arc::new(AtomicUsize::new(0));
    let reattached_cb = reattached.clone();
    let proxy_b = NvidiaProxy::from_upgrade_state_with_pins(
        SharedFakeRm(driver.clone()),
        decoded,
        BrokerRole::Standby,
        move |pe| {
            reattached_cb.fetch_add(1, Ordering::SeqCst);
            Ok(GuestPin::new(pe.extent, pe.address_space, || {}))
        },
    )
    .unwrap();
    assert_eq!(reattached.load(Ordering::SeqCst), 1);
    assert_eq!(proxy_b.role(), BrokerRole::Standby);

    // Standby refuses mutating operations until commit_active().
    assert!(matches!(
        proxy_b.open_ctl(0),
        Err(PassthroughError::StandbyRoleViolation(_))
    ));

    // Promote Warden B to Active and drop Warden A (Warden A drop must NOT unmap broker mappings).
    proxy_b.commit_active();
    drop(proxy_a);
    assert_eq!(driver.maps.lock().unwrap().len(), 1);
    assert_eq!(proxy_b.role(), BrokerRole::Active);
    assert_eq!(proxy_b.mmap_length(gpu0.guest_fd), Some(0x3000));
    assert_eq!(proxy_b.os_descriptor_mappings(), 1);
    assert_eq!(proxy_b.with_pinned_extents(|t| t.pin_count()), 1);

    // New FD open on Warden B must never collide with restored GuestFds.
    let ctl3 = proxy_b.open_ctl(0).unwrap();
    assert_ne!(ctl3.guest_fd, ctl2.guest_fd);
    assert_ne!(ctl3.guest_fd, gpu0.guest_fd);
    assert_ne!(ctl3.guest_fd, uvm.guest_fd);

    // Post-handover RM control through Warden B using Warden A's live c2 handle!
    let ids = rm_control_get_attached_ids(&proxy_b, ctl2.guest_fd, c2, &mem);
    assert_eq!(ids.gpu_ids[0], VIRTUAL_GPU_ID_BASE);
    assert_eq!(ids.gpu_ids[1], 0xFFFF_FFFF);

    // Post-handover RM free of the duplicated OS-descriptor object on Warden B
    // must release the pin AND unmap the broker's transient mapping!
    let free_p = Nvos00Parameters {
        h_root: NvHandle(c2),
        h_object_parent: NvHandle(c2),
        h_object_old: NvHandle(0x7202),
        status: 0,
    };
    mem.write_bytes(A, &free_p.to_bytes()).unwrap();
    proxy_b
        .ioctl(
            IoctlCaller::Guest,
            ctl2.guest_fd,
            nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE),
            A,
            Nvos00Parameters::SIZE,
            &mem,
        )
        .unwrap();
    assert_eq!(proxy_b.os_descriptor_mappings(), 0);
    assert_eq!(proxy_b.with_pinned_extents(|t| t.pin_count()), 0);
    assert!(
        driver.maps.lock().unwrap().is_empty(),
        "broker transient mapping must be unmapped when Warden B frees the last handle"
    );
}

#[test]
fn quiesce_abort_resumes_warden_a_and_armed_snapshot_gate_refuses_export() {
    let driver = Arc::new(FakeRm::new());
    let proxy = Arc::new(
        NvidiaProxy::with_driver_version_str(
            SharedFakeRm(driver),
            vec![assigned_host_config()],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        )
        .unwrap(),
    );
    let ctl = proxy.open_ctl(0).unwrap();

    // Quiesce -> abort -> resume restores Warden A cleanly.
    let _state = proxy
        .quiesce_and_export_upgrade_state(Duration::from_secs(1))
        .unwrap();
    assert!(matches!(proxy.open_ctl(0), Err(PassthroughError::Fenced)));
    proxy.resume_after_aborted_upgrade();
    let ctl2 = proxy.open_ctl(0).unwrap();
    assert_ne!(ctl.guest_fd, ctl2.guest_fd);

    // Armed SnapshotGate must refuse both export methods (and leave Warden A unfenced on error).
    proxy.arm_gate_after_locks(true).unwrap();
    assert!(matches!(
        proxy.export_upgrade_state(),
        Err(PassthroughError::InvalidArgument(_))
    ));
    assert!(matches!(
        proxy.quiesce_and_export_upgrade_state(Duration::from_secs(1)),
        Err(PassthroughError::InvalidArgument(_))
    ));
    assert!(!proxy.passthrough().in_flight_tracker().is_fenced());
    proxy.open_gate();
    assert!(proxy.export_upgrade_state().is_ok());

    // Pre-existing lease fence must make quiesce_and_export_upgrade_state fail
    // with Fenced WITHOUT clearing the lease fence.
    proxy.trigger_lease_fence();
    assert!(matches!(
        proxy.quiesce_and_export_upgrade_state(Duration::from_millis(50)),
        Err(PassthroughError::Fenced)
    ));
    assert!(proxy.passthrough().in_flight_tracker().is_fenced());
    proxy.clear_lease_fence();

    // Concurrent in-flight ioctl must drain cleanly while new callers are fenced.
    let guard = proxy.passthrough().in_flight_tracker().enter().unwrap();
    // Zero timeout while an ioctl is in flight must return DrainTimedOut and unfence.
    assert!(matches!(
        proxy.quiesce_and_export_upgrade_state(Duration::from_millis(10)),
        Err(PassthroughError::DrainTimedOut { remaining: 1 })
    ));
    assert!(!proxy.passthrough().in_flight_tracker().is_fenced());

    // Spawning a thread to drop the in-flight guard after 20 ms lets quiesce succeed.
    let proxy_t = proxy.clone();
    let handle = std::thread::spawn(move || {
        proxy_t
            .quiesce_and_export_upgrade_state(Duration::from_secs(2))
            .unwrap()
    });
    // Wait until the quiesce thread arms the fence, verify a new open_ctl is rejected,
    // then drop the in-flight guard so quiesce completes.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !proxy.passthrough().in_flight_tracker().is_fenced() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(matches!(proxy.open_ctl(0), Err(PassthroughError::Fenced)));
    drop(guard);
    let drained_state = handle.join().unwrap();
    assert_eq!(drained_state.open_fds.len(), 2);
}

#[test]
fn snapshot_gate_armed_ioctl_does_not_deadlock_wait_quiesced_drain() {
    let driver = Arc::new(FakeRm::new());
    let proxy = Arc::new(
        NvidiaProxy::with_driver_version_str(
            SharedFakeRm(driver),
            vec![assigned_host_config()],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        )
        .unwrap(),
    );
    let ctl = proxy.open_ctl(0).unwrap();

    // Arm the snapshot gate as the snapshot coordinator does before draining in-flight ioctls.
    proxy.arm_gate_after_locks(true).unwrap();

    let p = Arc::clone(&proxy);
    let ctl_fd = ctl.guest_fd;
    let parked = std::thread::spawn(move || {
        let mem = PinnedGuestMem::new(RegionId(7), 0x1000, 0x4000);
        // State-creating RM_ALLOC must park on SnapshotGate BEFORE entering InFlightTracker.
        alloc_root_client(&p, ctl_fd, &mem)
    });

    // Give the guest thread time to enter `gate.enter_operation` and park.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while proxy.gate().held_waiter_count() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "guest ioctl did not park on armed snapshot gate"
        );
        std::thread::yield_now();
    }

    // Must drain immediately with zero in-flight operations (no deadlock with parked waiter).
    assert_eq!(proxy.passthrough().in_flight_tracker().in_flight_count(), 0);
    proxy
        .passthrough()
        .in_flight_tracker()
        .wait_quiesced_drain(Duration::from_millis(200))
        .expect("wait_quiesced_drain must not deadlock on gate-parked state-creating ioctl");

    proxy.open_gate();
    let client = parked.join().unwrap();
    assert_ne!(client, 0);
}

#[test]
fn concurrent_lease_fence_survives_upgrade_abort_and_drain_timeout() {
    let driver = Arc::new(FakeRm::new());
    let proxy = Arc::new(
        NvidiaProxy::with_driver_version_str(
            SharedFakeRm(driver),
            vec![assigned_host_config()],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        )
        .unwrap(),
    );
    let _ctl = proxy.open_ctl(0).unwrap();
    let tracker = proxy.passthrough().in_flight_tracker();

    // Case A: lease fence fires after quiesce_and_export_upgrade_state succeeds,
    // then coordinator aborts handover via resume_after_aborted_upgrade().
    let _exported = proxy
        .quiesce_and_export_upgrade_state(Duration::from_secs(1))
        .unwrap();
    assert!(tracker.is_upgrade_fenced());
    assert!(!tracker.is_lease_fenced());

    proxy.trigger_lease_fence();
    assert!(tracker.is_lease_fenced());
    assert!(tracker.is_upgrade_fenced());

    proxy.resume_after_aborted_upgrade();
    assert!(!tracker.is_upgrade_fenced());
    assert!(
        tracker.is_lease_fenced(),
        "resume_after_aborted_upgrade must never clear a concurrent lease fence"
    );
    assert!(tracker.is_fenced());
    assert!(matches!(proxy.open_ctl(0), Err(PassthroughError::Fenced)));

    // Clear lease fence and confirm normal operation resumes.
    proxy.clear_lease_fence();
    assert!(!tracker.is_fenced());
    let _ctl2 = proxy.open_ctl(0).unwrap();

    // Case B: lease fence fires while fence_and_drain is blocked waiting for an
    // in-flight op; fence_and_drain must abort immediately with Fenced, clear
    // UPGRADE_FENCE, and preserve LEASE_FENCE.
    let guard = tracker.enter().unwrap();
    let p = Arc::clone(&proxy);
    let started = std::time::Instant::now();
    let handle =
        std::thread::spawn(move || p.quiesce_and_export_upgrade_state(Duration::from_secs(5)));
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !tracker.is_upgrade_fenced() {
        assert!(std::time::Instant::now() < wait_deadline);
        std::thread::yield_now();
    }
    proxy.trigger_lease_fence();
    let res = handle.join().unwrap();
    assert!(
        matches!(res, Err(PassthroughError::Fenced)),
        "expected Fenced on concurrent lease fence during drain, got {res:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "fence_and_drain must wake immediately on lease fence instead of waiting for timeout"
    );
    assert!(!tracker.is_upgrade_fenced());
    assert!(tracker.is_lease_fenced());
    drop(guard);

    proxy.clear_lease_fence();
    assert!(!tracker.is_fenced());

    // Case C: pure drain timeout clears UPGRADE_FENCE cleanly when no lease fence fired.
    let guard2 = tracker.enter().unwrap();
    let err = proxy
        .quiesce_and_export_upgrade_state(Duration::from_millis(20))
        .unwrap_err();
    assert!(matches!(
        err,
        PassthroughError::DrainTimedOut { remaining: 1 }
    ));
    assert!(!tracker.is_upgrade_fenced());
    assert!(!tracker.is_fenced());
    drop(guard2);
}

#[test]
fn upgrade_state_tampering_and_wire_corruption_fail_closed() {
    let driver = Arc::new(FakeRm::new());
    let proxy = NvidiaProxy::with_driver_version_str(
        SharedFakeRm(driver.clone()),
        vec![assigned_host_config()],
        CapabilityMask::DEFAULT_COMPUTE,
        DRIVER_VERSION,
        false,
    )
    .unwrap();
    let ctl = proxy.open_ctl(0).unwrap();
    let uvm = proxy.open_uvm(0).unwrap();
    let mem = PinnedGuestMem::new(RegionId(3), 0x1000, 0x4000);
    let c1 = alloc_root_client(&proxy, ctl.guest_fd, &mem);
    let base = proxy.export_upgrade_state().unwrap();
    let wire = base.encode().unwrap();

    // 1. Wire corruption checks.
    assert!(NvidiaUpgradeState::decode(&[]).is_err());
    let mut bad_magic = wire.clone();
    bad_magic[0] ^= 0xFF;
    assert!(NvidiaUpgradeState::decode(&bad_magic).is_err());
    let mut bad_ver = wire.clone();
    bad_ver[8..12].copy_from_slice(&99u32.to_le_bytes());
    assert!(NvidiaUpgradeState::decode(&bad_ver).is_err());
    let mut old_ver = wire.clone();
    old_ver[8..12].copy_from_slice(&1u32.to_le_bytes());
    assert!(
        NvidiaUpgradeState::decode(&old_ver)
            .unwrap_err()
            .to_string()
            .contains("unsupported upgrade state wire version 1")
    );
    assert!(NvidiaUpgradeState::decode(&wire[..wire.len() - 1]).is_err());
    let mut trailing = wire.clone();
    trailing.push(0);
    assert!(NvidiaUpgradeState::decode(&trailing).is_err());

    // 1b. Crafted tiny payloads declaring huge vector counts must be rejected
    // upfront against remaining bytes before any Vec::with_capacity allocation.
    {
        // Header + 0 GPUs + caps(0) + driver_abi(None) + open_fds_count = 65_536.
        let mut oom_fds = Vec::new();
        oom_fds.extend_from_slice(b"RVNVUPG\0");
        oom_fds.extend_from_slice(&2u32.to_le_bytes());
        oom_fds.extend_from_slice(&0u32.to_le_bytes()); // assigned_gpus
        oom_fds.extend_from_slice(&0u32.to_le_bytes()); // capabilities
        oom_fds.push(0u8); // driver_abi = None
        oom_fds.extend_from_slice(&65_536u32.to_le_bytes()); // open_fds
        let err = NvidiaUpgradeState::decode(&oom_fds).unwrap_err();
        assert!(
            err.to_string().contains("remaining"),
            "expected remaining-bytes rejection for open_fds DoS payload, got: {err}"
        );

        // Header + 0 GPUs + caps(0) + driver_abi(None) + 0 open_fds
        // + object_tree totals(0,0) + object_tree count = 1_048_576.
        let mut oom_objs = Vec::new();
        oom_objs.extend_from_slice(b"RVNVUPG\0");
        oom_objs.extend_from_slice(&2u32.to_le_bytes());
        oom_objs.extend_from_slice(&0u32.to_le_bytes()); // assigned_gpus
        oom_objs.extend_from_slice(&0u32.to_le_bytes()); // capabilities
        oom_objs.push(0u8); // driver_abi = None
        oom_objs.extend_from_slice(&0u32.to_le_bytes()); // open_fds
        oom_objs.extend_from_slice(&0u64.to_le_bytes()); // total_device_vram_bytes
        oom_objs.extend_from_slice(&0u64.to_le_bytes()); // total_uvm_bytes
        oom_objs.extend_from_slice(&1_048_576u32.to_le_bytes()); // object_tree count
        let err = NvidiaUpgradeState::decode(&oom_objs).unwrap_err();
        assert!(
            err.to_string().contains("remaining"),
            "expected remaining-bytes rejection for object_tree DoS payload, got: {err}"
        );
    }

    let expect_reject = |label: &str, state: NvidiaUpgradeState| {
        let res = NvidiaProxy::from_upgrade_state(
            SharedFakeRm(driver.clone()),
            state,
            BrokerRole::Standby,
        );
        assert!(
            res.is_err(),
            "tampered upgrade state `{label}` must be rejected"
        );
    };

    // 2. Non-contiguous virtual_index.
    let mut s = base.clone();
    s.assigned_gpus[0].virtual_index = 2;
    expect_reject("non-contiguous virtual_index", s);

    // 3. Duplicate virtual_gpu_id.
    let mut s = base.clone();
    let mut second = s.assigned_gpus[0].clone();
    second.virtual_index = 1;
    s.assigned_gpus.push(second);
    expect_reject("duplicate virtual_gpu_id", s);

    // 4. Too many assigned GPUs.
    let mut s = base.clone();
    s.assigned_gpus = (0..=NV_MAX_DEVICES)
        .map(|i| {
            let mut g = base.assigned_gpus[0].clone();
            g.virtual_index = i as u32;
            g.virtual_gpu_id = VIRTUAL_GPU_ID_BASE + i as u32;
            g
        })
        .collect();
    expect_reject("assigned_gpus > NV_MAX_DEVICES", s);

    // 5. Duplicate GuestFd / duplicate BrokerFdId / u32::MAX GuestFd.
    let mut s = base.clone();
    let mut dup_gfd = s.open_fds[0].clone();
    dup_gfd.broker_fd = BrokerFdId(9999);
    s.open_fds.push(dup_gfd);
    expect_reject("duplicate guest_fd", s);

    let mut s = base.clone();
    let mut dup_bfd = s.open_fds[0].clone();
    dup_bfd.guest_fd = GuestFd(9999);
    s.open_fds.push(dup_bfd);
    expect_reject("duplicate broker_fd", s);

    let mut s = base.clone();
    s.open_fds.push(PassthroughFd {
        guest_fd: GuestFd(u32::MAX),
        broker_fd: BrokerFdId(8888),
        device_kind: VirtualDeviceKind::NvidiaCtl,
        virtual_minor: 255,
        capabilities: CapabilityMask::DEFAULT_COMPUTE,
        open_flags: 0,
        non_savable: false,
        uvm_mappings_untracked: false,
    });
    expect_reject("guest_fd == u32::MAX", s);

    let mut s = base.clone();
    s.open_fds[0].uvm_mappings_untracked = true;
    expect_reject("uvm_mappings_untracked on non-UVM fd", s);

    // 6. Tampered RM object tree VRAM total / RootClient invariants.
    let mut s = base.clone();
    s.object_tree.total_device_vram_bytes = 4096;
    expect_reject("mismatched vram total", s);

    let mut s = base.clone();
    s.object_tree.entries.push(RmObjectSnapshotEntry {
        client: RmClientHandle(0xBEEF),
        object: RmObjectHandle(0x1234),
        parent: None,
        kind: RmObjectKind::RootClient,
        extra_deps: Vec::new(),
    });
    expect_reject("RootClient object != client", s);

    // 6b. Tightened cross-table validation: FD capabilities superset, GPU
    // minor out-of-range or mismatched, non-RootClient missing parent, and
    // Device/SubDevice virtual_gpu_index out of range.
    let mut s = base.clone();
    s.open_fds[0].capabilities = CapabilityMask(s.capabilities.0 | (1 << 30));
    expect_reject("open_fd capabilities superset of proxy", s);

    let mut s = base.clone();
    s.open_fds.push(PassthroughFd {
        guest_fd: GuestFd(5555),
        broker_fd: BrokerFdId(5555),
        device_kind: VirtualDeviceKind::NvidiaGpu { virtual_minor: 99 },
        virtual_minor: 99,
        capabilities: CapabilityMask::DEFAULT_COMPUTE,
        open_flags: 0,
        non_savable: false,
        uvm_mappings_untracked: false,
    });
    expect_reject("open_fd NvidiaGpu virtual_minor out of range", s);

    let mut s = base.clone();
    s.open_fds.push(PassthroughFd {
        guest_fd: GuestFd(5556),
        broker_fd: BrokerFdId(5556),
        device_kind: VirtualDeviceKind::NvidiaGpu { virtual_minor: 0 },
        virtual_minor: 1,
        capabilities: CapabilityMask::DEFAULT_COMPUTE,
        open_flags: 0,
        non_savable: false,
        uvm_mappings_untracked: false,
    });
    expect_reject("open_fd NvidiaGpu virtual_minor mismatch", s);

    let mut s = base.clone();
    s.object_tree.entries.push(RmObjectSnapshotEntry {
        client: RmClientHandle(c1),
        object: RmObjectHandle(0x5001),
        parent: None,
        kind: RmObjectKind::ComputeContext,
        extra_deps: Vec::new(),
    });
    expect_reject("non-RootClient with parent: None", s);

    let mut s = base.clone();
    s.object_tree.entries.push(RmObjectSnapshotEntry {
        client: RmClientHandle(c1),
        object: RmObjectHandle(0x5002),
        parent: Some(RmObjectHandle(c1)),
        kind: RmObjectKind::Device {
            virtual_gpu_index: 99,
        },
        extra_deps: Vec::new(),
    });
    expect_reject("Device virtual_gpu_index out of range", s);

    let mut s = base.clone();
    s.object_tree.entries.push(RmObjectSnapshotEntry {
        client: RmClientHandle(c1),
        object: RmObjectHandle(0x5003),
        parent: Some(RmObjectHandle(c1)),
        kind: RmObjectKind::SubDevice {
            virtual_gpu_index: 99,
        },
        extra_deps: Vec::new(),
    });
    expect_reject("SubDevice virtual_gpu_index out of range", s);

    // 7. uvm_sharing_added pointing to unknown FD or non-UVM FD or duplicate.
    let mut s = base.clone();
    s.uvm_sharing_added.push(GuestFd(424242));
    expect_reject("unknown uvm_sharing_added fd", s);

    let mut s = base.clone();
    s.uvm_sharing_added.push(ctl.guest_fd);
    expect_reject("non-UVM uvm_sharing_added fd", s);

    let mut s = base.clone();
    s.uvm_sharing_added = vec![uvm.guest_fd, uvm.guest_fd];
    expect_reject("duplicate uvm_sharing_added fd", s);

    // 8. mmap_contexts referencing unknown FD.
    let mut s = base.clone();
    s.mmap_contexts.insert(GuestFd(77777), 4096);
    expect_reject("unknown mmap_contexts fd", s);

    // 9. device_instances out of range.
    let mut s = base.clone();
    s.device_instances.insert(5, 0);
    expect_reject("out-of-range device_instances", s);

    // 10. client_fds referencing closed broker FD or unknown client.
    let mut s = base.clone();
    s.client_fds.insert(c1, BrokerFdId(77777));
    expect_reject("client_fds unopened broker_fd", s);

    let mut s = base.clone();
    s.client_fds.insert(0xDEAD_BEEF, ctl.broker_fd);
    expect_reject("client_fds unknown client", s);

    // 11. Pinned extent snapshot with zero next_pin_id or unopened non-os_desc owner_fd.
    let mut s = base.clone();
    s.pinned_extents.next_pin_id = 0;
    expect_reject("pinned next_pin_id == 0", s);

    let mut s = base.clone();
    s.pinned_extents.next_pin_id = 2;
    s.pinned_extents.pins.push(PinnedExtent {
        id: PinId(1),
        owner_fd: BrokerFdId(99999),
        address_space: AddressSpaceId(1),
        guest_range: GuestRange::new(0x1000, 0x1000),
        extent: ExtentRun {
            region: RegionId(1),
            offset: 0,
            len: 0x1000,
        },
        rm_owner: None,
    });
    expect_reject("pinned extent unopened owner_fd", s);

    // 12. os_desc_pins with empty owners / missing pinned_extents / mismatched reattach_pin.
    let mut s = base.clone();
    s.os_desc_pins.push(OsDescPinUpgradeEntry {
        pin_id: PinId(1),
        extra_pin_ids: Vec::new(),
        mapping: TransientMapId(1),
        owners: Vec::new(),
    });
    expect_reject("os_desc_pins empty owners", s);

    let mut s = base.clone();
    s.pinned_extents.next_pin_id = 2;
    let pe = PinnedExtent {
        id: PinId(1),
        owner_fd: ctl.broker_fd,
        address_space: AddressSpaceId(1),
        guest_range: GuestRange::new(0x2000, 0x1000),
        extent: ExtentRun {
            region: RegionId(2),
            offset: 0,
            len: 0x1000,
        },
        rm_owner: Some((c1, 0x9001)),
    };
    s.pinned_extents.pins.push(pe);
    s.object_tree.entries.push(RmObjectSnapshotEntry {
        client: RmClientHandle(c1),
        object: RmObjectHandle(0x9001),
        parent: Some(RmObjectHandle(c1)),
        kind: RmObjectKind::HostPinnedMemory { pin_id: PinId(1) },
        extra_deps: Vec::new(),
    });
    s.os_desc_pins.push(OsDescPinUpgradeEntry {
        pin_id: PinId(1),
        extra_pin_ids: Vec::new(),
        mapping: TransientMapId(5),
        owners: vec![(c1, 0x9001)],
    });
    // Valid state succeeds with matching reattach_pin...
    assert!(
        NvidiaProxy::from_upgrade_state_with_pins(
            SharedFakeRm(driver.clone()),
            s.clone(),
            BrokerRole::Standby,
            |p| Ok(GuestPin::new(p.extent, p.address_space, || {})),
        )
        .is_ok()
    );
    // ...and fails closed if reattach_pin returns a mismatched extent!
    let wrong_extent = ExtentRun {
        region: RegionId(99),
        offset: 0,
        len: 0x1000,
    };
    assert!(
        NvidiaProxy::from_upgrade_state_with_pins(
            SharedFakeRm(driver),
            s,
            BrokerRole::Standby,
            |p| Ok(GuestPin::new(wrong_extent, p.address_space, || {})),
        )
        .is_err()
    );
}

#[test]
fn upgrade_state_roundtrips_unqualified_driver_abi_and_none_abi() {
    let driver = Arc::new(FakeRm::new());
    let none_proxy = NvidiaProxy::new(
        SharedFakeRm(driver.clone()),
        vec![assigned_host_config()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let none_state = none_proxy.export_upgrade_state().unwrap();
    let decoded = NvidiaUpgradeState::decode(&none_state.encode().unwrap()).unwrap();
    assert_eq!(decoded.driver_abi, None);

    // Check an unqualified version if any exists in the version tree; otherwise check Supported.
    let v = DriverVersion::parse(DRIVER_VERSION).unwrap();
    let abi = DriverAbi::for_version(v, true).unwrap();
    let mut with_abi = none_state;
    with_abi.driver_abi = Some(abi);
    let decoded = NvidiaUpgradeState::decode(&with_abi.encode().unwrap()).unwrap();
    assert_eq!(decoded.driver_abi, Some(abi));
}

// ===========================================================================
// Linux real `rvisor-warden-gpuio` broker & live RTX 5090 handover tests
// ===========================================================================

#[cfg(target_os = "linux")]
mod linux_broker {
    use std::fs::{self, OpenOptions};
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::{ExtentRun, Prot, RegionId};
    use rvisor_warden_gpu::abi::constants as c;
    use rvisor_warden_gpu::abi::structs::{
        Nv0000CtrlGpuGetAttachedIdsParams, Nv0000CtrlGpuGetIdInfoV2Params,
        Nv0000CtrlGpuGetUuidFromGpuIdParams, Nv0080AllocParameters, Nv2080AllocParameters,
        NvIoctlCardInfo, NvIoctlNvos02ParametersWithFd, NvIoctlRegisterFd, Nvos00Parameters,
        Nvos02Parameters, Nvos54Parameters, Nvos64Parameters, UvmInitializeParams,
        UvmRegisterGpuParams,
    };
    use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion, NvHandle, NvP64, NvUuid};
    use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
    use rvisor_warden_gpu::inventory::host_gpu_inventory;
    use rvisor_warden_gpu::nvidia::{
        HostGpuConfig, IoctlCaller, NV01_ROOT_CLIENT, NvidiaProxy, NvidiaUpgradeState,
        VIRTUAL_GPU_ID_BASE,
    };
    use rvisor_warden_gpu::passthrough::{
        AtomicGuestMemory, BrokerRole, BrokerTransport, CapabilityMask, GuestMemory, GuestPin,
        PassthroughError, identity_fd_table,
    };
    use rvisor_warden_gpu::pinned::AddressSpaceId;
    use rvisor_warden_gpuio::{BrokerConfig, BrokerServer, BrokerShutdownHandle};

    use super::{A, B, MEM_BASE, MEM_LEN, PIN_VA, nv_iowr};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);
    static ARENA_SEQ: AtomicU64 = AtomicU64::new(0);

    fn next_arena_base() -> u64 {
        let idx = ARENA_SEQ.fetch_add(1, Ordering::Relaxed);
        0x0000_2600_0000_0000u64 + idx * 0x0000_0010_0000_0000u64
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "rvisor-nv-upgrade-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct InProcessBroker {
        socket_path: PathBuf,
        shutdown: BrokerShutdownHandle,
        thread: Option<JoinHandle<()>>,
    }

    impl InProcessBroker {
        fn start(dir: &TempDir, allow_prefix: &str) -> Self {
            let socket_path = dir.path().join("broker.sock");
            let mut cfg = BrokerConfig::new(&socket_path);
            cfg.arena_base = next_arena_base();
            cfg.arena_size = 2 * 1024 * 1024;
            cfg.allowed_prefixes = vec![PathBuf::from(allow_prefix)];
            let server = BrokerServer::bind(cfg).expect("bind BrokerServer");
            let shutdown = server.shutdown_handle();
            let thread = thread::spawn(move || {
                let _ = server.run();
            });
            Self {
                socket_path,
                shutdown,
                thread: Some(thread),
            }
        }
    }

    impl Drop for InProcessBroker {
        fn drop(&mut self) {
            self.shutdown.shutdown();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    struct FileBackedPinMem {
        inner: AtomicGuestMemory,
        region: RegionId,
        len: u64,
    }

    impl GuestMemory for FileBackedPinMem {
        fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
            self.inner.read_bytes(addr, buf)
        }
        fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
            self.inner.write_bytes(addr, data)
        }
        fn pin_backing(
            &self,
            addr: u64,
            len: u64,
            _write: bool,
        ) -> Result<GuestPin, PassthroughError> {
            if addr < PIN_VA || addr + len > PIN_VA + self.len {
                return Err(PassthroughError::InvalidArgument(
                    "range outside file-backed pin region".into(),
                ));
            }
            let extent = ExtentRun {
                region: self.region,
                offset: addr - PIN_VA,
                len,
            };
            Ok(GuestPin::new(extent, AddressSpaceId(1), || {}))
        }
    }

    #[test]
    fn abandon_broker_fences_proxy_and_permanently_closes_transport() {
        use rvisor_warden_gpu::nvidia::GateState;
        use rvisor_warden_gpuio::BrokerError;

        let dir = TempDir::new("abandon");
        let broker = InProcessBroker::start(&dir, "/dev");
        let transport = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
        let proxy = NvidiaProxy::new(transport, vec![], CapabilityMask::DEFAULT_COMPUTE);
        let client = proxy.passthrough().broker().client();
        assert_eq!(client.ping(1), Ok(1));

        proxy.abandon_broker();
        assert_eq!(proxy.gate().state(), GateState::Fenced);
        let tracker = proxy.passthrough().in_flight_tracker();
        assert!(tracker.is_lease_fenced());
        proxy.clear_lease_fence();
        tracker.clear_upgrade_fence();
        proxy.open_gate();
        assert_eq!(proxy.gate().state(), GateState::Fenced);
        assert!(tracker.is_lease_fenced());
        assert!(tracker.is_fenced());
        assert_eq!(client.ping(2), Err(BrokerError::Closed));

        let deadline = Instant::now() + Duration::from_secs(10);
        while !broker.thread.as_ref().unwrap().is_finished() {
            assert!(
                Instant::now() < deadline,
                "broker never observed disconnect"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn real_gpuio_broker_preserves_transient_mapping_across_blue_green_handover() {
        let dir = TempDir::new("real-broker");
        let broker = InProcessBroker::start(&dir, "/dev");

        // Create a real backing file to import as RegionId(1) for MapTransient.
        let backing_path = dir.path().join("backing.bin");
        let backing_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&backing_path)
            .unwrap();
        backing_file.set_len(64 * 1024).unwrap();
        let backing_fd: OwnedFd = backing_file.into();

        let t_a = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
        let token = t_a.register_local_fd(backing_fd);
        let region_bfd = t_a.import_fd(token).unwrap();
        t_a.register_region_fd(RegionId(1), region_bfd);

        let extent = ExtentRun {
            region: RegionId(1),
            offset: 0,
            len: 4096,
        };
        let tm = t_a
            .map_transient(extent, Prot::READ.union(Prot::WRITE))
            .unwrap();
        assert_eq!(t_a.get_state().unwrap().transient_mapping_count, 1);

        // Attach Standby Warden B, promote Active, detach Warden A.
        let t_b = GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap();
        let epoch = t_b.commit_active().unwrap();
        assert_eq!(epoch, 2);
        t_a.detach().unwrap();

        // Broker MUST preserve the transient mapping after Warden A detached!
        assert_eq!(t_b.get_state().unwrap().transient_mapping_count, 1);

        // Warden B unmaps the transient mapping and closes the region FD cleanly.
        t_b.unmap_transient(tm.id).unwrap();
        assert_eq!(t_b.get_state().unwrap().transient_mapping_count, 0);
        t_b.close_fd(region_bfd).unwrap();
        t_b.detach().unwrap();
    }

    /// Live RTX 5090 / native NVIDIA blue-green warden handover test gated by
    /// `RVISOR_REQUIRE_NVIDIA=1`: allocates real RM client, device, subdevice,
    /// OS-descriptor pinned extent + broker transient map, and UVM registration
    /// through Warden A, hands over live to Standby Warden B (`AttachStandby ->
    /// export -> encode/decode -> import -> CommitActive -> Detach Warden A`)
    /// with ZERO GPU checkpoint, then runs RM controls and clean frees on
    /// Warden B using Warden A's handles!
    #[test]
    fn live_nvidia_blue_green_handover_under_rm_uvm_and_os_desc() {
        if std::env::var_os("RVISOR_REQUIRE_NVIDIA").is_none_or(|v| v != "1") {
            println!(
                "skipping live_nvidia_blue_green_handover_under_rm_uvm_and_os_desc (RVISOR_REQUIRE_NVIDIA != 1)"
            );
            return;
        }

        let nv = host_gpu_inventory(Path::new("/"))
            .unwrap()
            .nvidia
            .expect("RVISOR_REQUIRE_NVIDIA=1 requires an NVIDIA host");
        let g0 = nv
            .gpus
            .iter()
            .find(|g| !g.excluded)
            .expect("need at least 1 non-excluded NVIDIA GPU");
        let host_uuid = g0.uuid.expect("host GPU UUID populated");

        let dir = TempDir::new("live-nv");
        let broker = InProcessBroker::start(&dir, "/dev");

        // Backing file in shmem (/dev/shm) for a real 2 MiB OS-descriptor pinned extent.
        // Linux `pin_user_pages(FOLL_LONGTERM)` (used by nvidia.ko's `os_lock_user_pages`)
        // accepts shmem/memfd-backed mappings just like real rvisor guest RAM, whereas
        // ext4-backed files are rejected by the kernel.
        let pin_len: u64 = 2 * 1024 * 1024;
        let shm_dir_path = Path::new("/dev/shm").join(format!(
            "rvisor-nv-upgrade-shm-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&shm_dir_path).unwrap();
        let _shm_guard = TempDir(shm_dir_path.clone());
        let backing_path = shm_dir_path.join("os_desc_2m.bin");
        let backing_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&backing_path)
            .unwrap();
        backing_file.set_len(pin_len).unwrap();
        let backing_fd: OwnedFd = backing_file.into();

        let t_a = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
        let region_token = t_a.register_local_fd(backing_fd);
        let region_bfd = t_a.import_fd(region_token).unwrap();
        t_a.register_region_fd(RegionId(1), region_bfd);

        // Query host RM gpu_id for g0.device.minor via NV_ESC_CARD_INFO on /dev/nvidiactl.
        let probe_ctl = t_a.open_device("/dev/nvidiactl", 2).unwrap();
        let mut cards_buf = vec![0u8; 32 * NvIoctlCardInfo::SIZE];
        let card_ret = t_a
            .ioctl(
                probe_ctl,
                nv_iowr(c::NV_ESC_CARD_INFO, cards_buf.len()),
                0,
                &mut cards_buf,
            )
            .unwrap();
        assert_eq!(card_ret, 0, "NV_ESC_CARD_INFO probe failed");
        t_a.close_fd(probe_ctl).unwrap();
        let rm_gpu_id = (0..32)
            .filter_map(|i| {
                NvIoctlCardInfo::from_bytes(
                    &cards_buf[i * NvIoctlCardInfo::SIZE..(i + 1) * NvIoctlCardInfo::SIZE],
                )
                .ok()
            })
            .find(|card| card.valid != 0 && card.minor_number == g0.device.minor)
            .expect("NV_ESC_CARD_INFO entry matching host minor")
            .gpu_id;

        let host_cfg = HostGpuConfig {
            host_minor: g0.device.minor,
            host_gpu_id: rm_gpu_id,
            pci_domain: 0,
            pci_bus: 0,
            pci_slot: 0,
            pci_function: 0,
            pci_vendor_id: g0.pci_vendor_id.unwrap_or(0x10de),
            pci_device_id: g0.pci_device_id.unwrap_or(0),
            model_name: g0.model.clone(),
            driver_version: nv.driver_version.clone(),
            uuid: host_uuid,
            total_vram_bytes: 32 << 30,
            mig_slice: None,
            guest_uuid: None,
            guest_pci: None,
        };

        let host_ver = DriverVersion::parse(&nv.driver_version).unwrap();
        let abi = DriverAbi::for_version(host_ver, true).unwrap_or_else(|_| {
            let newest = DriverAbi::version_nodes()
                .iter()
                .map(|n| n.version)
                .filter(|n| n.major == host_ver.major)
                .max()
                .expect("matching major-branch ABI profile");
            DriverAbi::for_version(newest, true).unwrap()
        });
        let proxy_a =
            NvidiaProxy::with_driver_abi(t_a, vec![host_cfg], CapabilityMask::DEFAULT_COMPUTE, abi);

        let mem = FileBackedPinMem {
            inner: AtomicGuestMemory::new(MEM_BASE, MEM_LEN),
            region: RegionId(1),
            len: pin_len,
        };

        // 1. Warden A opens real /dev/nvidiactl, /dev/nvidia0, /dev/nvidia-uvm,
        //    and registers `ctl` on `gpu` via NV_ESC_REGISTER_FD (as libcuda does).
        let ctl = proxy_a.open_ctl(2).unwrap();
        let gpu = proxy_a.open_gpu(0, 2).unwrap();
        let uvm = proxy_a.open_uvm(2).unwrap();

        let reg_fd = NvIoctlRegisterFd {
            ctl_fd: ctl.guest_fd.0 as i32,
        };
        mem.write_bytes(A, &reg_fd.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl_with_fds(
                    IoctlCaller::Guest,
                    gpu.guest_fd,
                    nv_iowr(c::NV_ESC_REGISTER_FD, NvIoctlRegisterFd::SIZE),
                    A,
                    NvIoctlRegisterFd::SIZE,
                    &mem,
                    &identity_fd_table,
                )
                .unwrap(),
            0
        );

        // 2. Warden A allocates real NV01_ROOT_CLIENT.
        let root_req = Nvos64Parameters {
            h_root: NvHandle(0),
            h_object_parent: NvHandle(0),
            h_object_new: NvHandle(0),
            h_class: NV01_ROOT_CLIENT,
            p_alloc_parms: NvP64(0),
            p_rights_requested: NvP64(0),
            params_size: 0,
            flags: 0,
            status: 0,
        };
        mem.write_bytes(A, &root_req.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                    A,
                    Nvos64Parameters::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        let mut out = vec![0u8; Nvos64Parameters::SIZE];
        mem.read_bytes(A, &mut out).unwrap();
        let root_rep = Nvos64Parameters::from_bytes(&out).unwrap();
        assert_eq!(root_rep.status, 0, "real NV01_ROOT_CLIENT alloc failed");
        let h_client = root_rep.h_object_new.0;
        assert_ne!(h_client, 0);

        // 3. Warden A queries GET_ID_INFO_V2 -> allocates NV01_DEVICE_0 & NV20_SUBDEVICE_0.
        let id_req = Nv0000CtrlGpuGetIdInfoV2Params {
            gpu_id: VIRTUAL_GPU_ID_BASE,
            gpu_flags: 0,
            device_instance: 0,
            sub_device_instance: 0,
            sli_status: 0,
            board_id: 0,
            gpu_instance: 0,
            numa_id: 0,
        };
        mem.write_bytes(B, &id_req.to_bytes()).unwrap();
        let ctrl_id = Nvos54Parameters {
            h_client: NvHandle(h_client),
            h_object: NvHandle(h_client),
            cmd: c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
            flags: 0,
            params: NvP64(B),
            params_size: Nv0000CtrlGpuGetIdInfoV2Params::SIZE as u32,
            status: 0,
        };
        mem.write_bytes(A, &ctrl_id.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE),
                    A,
                    Nvos54Parameters::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        let mut ctrl_out = vec![0u8; Nvos54Parameters::SIZE];
        mem.read_bytes(A, &mut ctrl_out).unwrap();
        assert_eq!(Nvos54Parameters::from_bytes(&ctrl_out).unwrap().status, 0);

        const H_DEV: u32 = 0x0001_0001;
        const H_SUBDEV: u32 = 0x0001_0002;
        const H_OSDESC: u32 = 0x0001_0003;

        let dev_p = Nv0080AllocParameters {
            device_id: 0,
            h_client_share: NvHandle(0),
            h_target_client: NvHandle(0),
            h_target_device: NvHandle(0),
            flags: 0,
            va_space_size: 0,
            va_start_internal: 0,
            va_limit_internal: 0,
            va_mode: 0,
        };
        mem.write_bytes(B, &dev_p.to_bytes()).unwrap();
        let dev_alloc = Nvos64Parameters {
            h_root: NvHandle(h_client),
            h_object_parent: NvHandle(h_client),
            h_object_new: NvHandle(H_DEV),
            h_class: c::NV01_DEVICE_0.raw(),
            p_alloc_parms: NvP64(B),
            p_rights_requested: NvP64(0),
            params_size: Nv0080AllocParameters::SIZE as u32,
            flags: 0,
            status: 0,
        };
        mem.write_bytes(A, &dev_alloc.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                    A,
                    Nvos64Parameters::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        mem.read_bytes(A, &mut out).unwrap();
        assert_eq!(
            Nvos64Parameters::from_bytes(&out).unwrap().status,
            0,
            "real NV01_DEVICE_0 alloc failed"
        );

        let sub_p = Nv2080AllocParameters { sub_device_id: 0 };
        mem.write_bytes(B, &sub_p.to_bytes()).unwrap();
        let sub_alloc = Nvos64Parameters {
            h_root: NvHandle(h_client),
            h_object_parent: NvHandle(H_DEV),
            h_object_new: NvHandle(H_SUBDEV),
            h_class: c::NV20_SUBDEVICE_0.raw(),
            p_alloc_parms: NvP64(B),
            p_rights_requested: NvP64(0),
            params_size: Nv2080AllocParameters::SIZE as u32,
            flags: 0,
            status: 0,
        };
        mem.write_bytes(A, &sub_alloc.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                    A,
                    Nvos64Parameters::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        mem.read_bytes(A, &mut out).unwrap();
        assert_eq!(
            Nvos64Parameters::from_bytes(&out).unwrap().status,
            0,
            "real NV20_SUBDEVICE_0 alloc failed"
        );

        // 4. Warden A allocates real NV01_MEMORY_SYSTEM_OS_DESCRIPTOR on /dev/nvidia0
        //    (pins 2 MiB in broker; flags = MAPPING_NO_MAP | COHERENCY_CACHED | PHYSICALITY_NONCONTIGUOUS).
        let os_desc = NvIoctlNvos02ParametersWithFd {
            params: Nvos02Parameters {
                h_root: NvHandle(h_client),
                h_object_parent: NvHandle(H_DEV),
                h_object_new: NvHandle(H_OSDESC),
                h_class: c::NV01_MEMORY_SYSTEM_OS_DESCRIPTOR,
                flags: 0x4000_1010,
                p_memory: NvP64(PIN_VA),
                limit: pin_len - 1,
                status: 0,
            },
            fd: -1,
        };
        mem.write_bytes(A, &os_desc.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl(
                    IoctlCaller::Guest,
                    gpu.guest_fd,
                    nv_iowr(
                        c::NV_ESC_RM_ALLOC_MEMORY,
                        NvIoctlNvos02ParametersWithFd::SIZE
                    ),
                    A,
                    NvIoctlNvos02ParametersWithFd::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        let mut os_out = vec![0u8; NvIoctlNvos02ParametersWithFd::SIZE];
        mem.read_bytes(A, &mut os_out).unwrap();
        assert_eq!(
            NvIoctlNvos02ParametersWithFd::from_bytes(&os_out)
                .unwrap()
                .params
                .status,
            0,
            "real OS-descriptor alloc failed"
        );
        assert_eq!(
            proxy_a
                .passthrough()
                .broker()
                .get_state()
                .unwrap()
                .transient_mapping_count,
            1
        );

        // 5. Warden A initializes UVM and registers the GPU UUID!
        let uvm_init = UvmInitializeParams {
            flags: 0,
            rm_status: 0,
        };
        mem.write_bytes(A, &uvm_init.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl(
                    IoctlCaller::Guest,
                    uvm.guest_fd,
                    u64::from(c::UVM_INITIALIZE),
                    A,
                    UvmInitializeParams::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        let mut uvm_out = vec![0u8; UvmInitializeParams::SIZE];
        mem.read_bytes(A, &mut uvm_out).unwrap();
        assert_eq!(
            UvmInitializeParams::from_bytes(&uvm_out).unwrap().rm_status,
            0,
            "real UVM_INITIALIZE failed"
        );

        let uvm_reg = UvmRegisterGpuParams {
            gpu_uuid: NvUuid { uuid: host_uuid.0 },
            numa_enabled: 0,
            numa_node_id: -1,
            rm_ctrl_fd: -1,
            h_client: NvHandle(0),
            h_smc_part_ref: NvHandle(0),
            rm_status: 0,
        };
        mem.write_bytes(A, &uvm_reg.to_bytes()).unwrap();
        assert_eq!(
            proxy_a
                .ioctl(
                    IoctlCaller::Guest,
                    uvm.guest_fd,
                    u64::from(c::UVM_REGISTER_GPU),
                    A,
                    UvmRegisterGpuParams::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        let mut reg_out = vec![0u8; UvmRegisterGpuParams::SIZE];
        mem.read_bytes(A, &mut reg_out).unwrap();
        assert_eq!(
            UvmRegisterGpuParams::from_bytes(&reg_out)
                .unwrap()
                .rm_status,
            0,
            "real UVM_REGISTER_GPU failed"
        );

        // --- 6. LIVE BLUE-GREEN HANDOVER (Warden A -> Standby Warden B -> CommitActive -> Detach A) ---
        let t_b = GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap();
        let t0 = Instant::now();
        let exported = proxy_a
            .quiesce_and_export_upgrade_state(Duration::from_secs(2))
            .unwrap();
        let wire = exported.encode().unwrap();
        let decoded = NvidiaUpgradeState::decode(&wire).unwrap();
        let proxy_b = NvidiaProxy::from_upgrade_state(t_b, decoded, BrokerRole::Standby).unwrap();
        let epoch = proxy_b.passthrough().broker().commit_active().unwrap();
        proxy_b.commit_active();
        let handover_us = t0.elapsed().as_micros();
        assert_eq!(epoch, 2);

        // Detach Warden A cleanly (by closing/dropping its connection); broker stays alive!
        drop(proxy_a);
        assert_eq!(
            proxy_b
                .passthrough()
                .broker()
                .get_state()
                .unwrap()
                .transient_mapping_count,
            1,
            "broker must keep live OS-descriptor mapping across Warden A detach"
        );

        // --- 7. POST-HANDOVER LIVE RM CONTROLS ON WARDEN B USING WARDEN A'S HANDLES ---
        let attached_req = Nv0000CtrlGpuGetAttachedIdsParams { gpu_ids: [0; 32] };
        mem.write_bytes(B, &attached_req.to_bytes()).unwrap();
        let ctrl_attached = Nvos54Parameters {
            h_client: NvHandle(h_client),
            h_object: NvHandle(h_client),
            cmd: c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
            flags: 0,
            params: NvP64(B),
            params_size: Nv0000CtrlGpuGetAttachedIdsParams::SIZE as u32,
            status: 0,
        };
        mem.write_bytes(A, &ctrl_attached.to_bytes()).unwrap();
        assert_eq!(
            proxy_b
                .ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE),
                    A,
                    Nvos54Parameters::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        mem.read_bytes(A, &mut ctrl_out).unwrap();
        assert_eq!(Nvos54Parameters::from_bytes(&ctrl_out).unwrap().status, 0);
        let mut ids_buf = vec![0u8; Nv0000CtrlGpuGetAttachedIdsParams::SIZE];
        mem.read_bytes(B, &mut ids_buf).unwrap();
        let ids = Nv0000CtrlGpuGetAttachedIdsParams::from_bytes(&ids_buf).unwrap();
        assert_eq!(ids.gpu_ids[0], VIRTUAL_GPU_ID_BASE);

        // Query GPU UUID through Warden B on Warden A's h_client!
        let uuid_req = Nv0000CtrlGpuGetUuidFromGpuIdParams {
            gpu_id: VIRTUAL_GPU_ID_BASE,
            flags: 0,
            gpu_uuid: [0; 256],
            uuid_str_len: 0,
        };
        mem.write_bytes(B, &uuid_req.to_bytes()).unwrap();
        let ctrl_uuid = Nvos54Parameters {
            h_client: NvHandle(h_client),
            h_object: NvHandle(h_client),
            cmd: c::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID,
            flags: 0,
            params: NvP64(B),
            params_size: Nv0000CtrlGpuGetUuidFromGpuIdParams::SIZE as u32,
            status: 0,
        };
        mem.write_bytes(A, &ctrl_uuid.to_bytes()).unwrap();
        assert_eq!(
            proxy_b
                .ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE),
                    A,
                    Nvos54Parameters::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        mem.read_bytes(A, &mut ctrl_out).unwrap();
        assert_eq!(Nvos54Parameters::from_bytes(&ctrl_out).unwrap().status, 0);
        let mut uuid_buf = vec![0u8; Nv0000CtrlGpuGetUuidFromGpuIdParams::SIZE];
        mem.read_bytes(B, &mut uuid_buf).unwrap();
        let uuid_rep = Nv0000CtrlGpuGetUuidFromGpuIdParams::from_bytes(&uuid_buf).unwrap();
        let len = (uuid_rep.uuid_str_len as usize).min(uuid_rep.gpu_uuid.len());
        let uuid_str = std::str::from_utf8(&uuid_rep.gpu_uuid[..len])
            .expect("UTF-8 UUID string")
            .trim_end_matches('\0');
        assert_eq!(
            uuid_str,
            host_uuid.to_string(),
            "post-handover GPU UUID string must match assigned host GPU"
        );

        // 8. Warden B frees OS-descriptor object -> broker unmaps 2 MiB transient mapping!
        let free_os = Nvos00Parameters {
            h_root: NvHandle(h_client),
            h_object_parent: NvHandle(H_DEV),
            h_object_old: NvHandle(H_OSDESC),
            status: 0,
        };
        mem.write_bytes(A, &free_os.to_bytes()).unwrap();
        assert_eq!(
            proxy_b
                .ioctl(
                    IoctlCaller::Guest,
                    ctl.guest_fd,
                    nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE),
                    A,
                    Nvos00Parameters::SIZE,
                    &mem,
                )
                .unwrap(),
            0
        );
        assert_eq!(proxy_b.os_descriptor_mappings(), 0);
        assert_eq!(
            proxy_b
                .passthrough()
                .broker()
                .get_state()
                .unwrap()
                .transient_mapping_count,
            0,
            "Warden B RM_FREE must unmap Warden A's broker transient mapping"
        );

        // Clean teardown through Warden B.
        proxy_b.close_fd(uvm.guest_fd).unwrap();
        proxy_b.close_fd(gpu.guest_fd).unwrap();
        proxy_b.close_fd(ctl.guest_fd).unwrap();
        proxy_b.passthrough().broker().close_fd(region_bfd).unwrap();

        println!(
            "live_nvidia_blue_green_handover: PASS (handover_pause={handover_us} us, wire_bytes={})",
            wire.len()
        );
    }
}
