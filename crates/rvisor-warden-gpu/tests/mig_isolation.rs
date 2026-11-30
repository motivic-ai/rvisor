#![forbid(unsafe_code)]

//! Two-tenant MIG isolation acceptance tests.
//!
//! Verifies that two tenants assigned separate MIG slices of one physical GPU:
//! 1. Receive strictly disjoint `/dev/nvidia-caps/nvidia-cap*` device allowlists
//!    from [`rvisor_warden_gpu::inventory::host_gpu_inventory`] (`assignable_slots()` +
//!    `broker_nodes()`), never sibling slices and never `mig/config` or `mig/monitor`.
//! 2. On Linux, generate strictly disjoint `DeviceRule` sets for `rvisor-warden-gpuio`
//!    `DeviceCgroup` confinement.
//! 3. Through two concurrent [`NvidiaProxy`] instances sharing one RM driver, each
//!    tenant allocates its own `AMPERE_SMC_PARTITION_REF` + `AMPERE_SMC_EXEC_PARTITION_REF`
//!    and sees only its own virtual MIG UUID via `NVC637_CTRL_CMD_GET_UUID` /
//!    `NVC638_CTRL_CMD_GET_UUID` (never host GPU UUID or sibling slice UUID), while
//!    every cross-tenant escape (sibling `swizz_id`, sibling `exec_partition_id`,
//!    sibling `nvidia-cap` minor, sibling client handle,
//!    `NVC637_CTRL_CMD_EXEC_PARTITIONS_GET`, `NV2080_CTRL_CMD_GPU_GET_ACTIVE_PARTITION_IDS`)
//!    fails closed before reaching the driver.

#[path = "support/real_rm.rs"]
mod real_rm;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use real_rm::{A, ASSIGNED, B, DRIVER_VERSION, FakeRm, MEM_BASE, MEM_LEN, nv_iowr};
use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuGetIdInfoV2Params, Nv0080AllocParameters, Nv2080AllocParameters,
    Nvc637AllocationParameters, Nvc637CtrlGetUuidParams, Nvc638AllocationParameters,
    Nvc638CtrlGetUuidParams, Nvos54Parameters, Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion, NvHandle, NvP64};
use rvisor_warden_gpu::inventory::host_gpu_inventory;
use rvisor_warden_gpu::nvidia::{
    GpuUuid, HostGpuConfig, IoctlCaller, MigSliceAssignment, NvidiaProxy,
};
use rvisor_warden_gpu::passthrough::{
    AtomicGuestMemory, BrokerFdId, BrokerTransport, CapabilityMask, GuestFd, GuestMemory,
    PassthroughError, PassthroughFd, TransientMapId, TransientMapping, identity_fd_table,
};
use rvisor_warden_gpu::scrub::GpuSlotKey;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-gpu-mig-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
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

#[derive(Clone)]
struct SharedRm(Arc<FakeRm>);

impl BrokerTransport for SharedRm {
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

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn mig_host_config(
    gi_id: u32,
    ci_id: u32,
    gi_cap: u32,
    ci_cap: u32,
    uuid: [u8; 16],
) -> HostGpuConfig {
    HostGpuConfig {
        host_minor: ASSIGNED.minor,
        host_gpu_id: ASSIGNED.gpu_id,
        pci_domain: 0,
        pci_bus: 0x13,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2330, // H100 class
        model_name: "H100-MIG-Test".into(),
        driver_version: DRIVER_VERSION.into(),
        uuid: GpuUuid(ASSIGNED.uuid),
        total_vram_bytes: 80 << 30,
        mig_slice: Some(MigSliceAssignment {
            gi_id,
            ci_id,
            gi_cap_minor: gi_cap,
            ci_cap_minor: ci_cap,
            slice_profile: "1g.10gb".into(),
            mig_uuid: GpuUuid(uuid),
            memory_bytes: 10 << 30,
        }),
        guest_uuid: None,
        guest_pci: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn alloc_with_fds(
    proxy: &NvidiaProxy<SharedRm>,
    ctl: &PassthroughFd,
    mem: &AtomicGuestMemory,
    root: u32,
    parent: u32,
    new: u32,
    class: u32,
    params: &[u8],
) -> Result<(u32, u32), PassthroughError> {
    let p = Nvos64Parameters {
        h_root: NvHandle(root),
        h_object_parent: NvHandle(parent),
        h_object_new: NvHandle(new),
        h_class: class,
        p_alloc_parms: NvP64(if params.is_empty() { 0 } else { B }),
        ..Default::default()
    };
    mem.write_bytes(A, &p.to_bytes()).unwrap();
    if !params.is_empty() {
        mem.write_bytes(B, params).unwrap();
    }
    let ret = proxy.ioctl_with_fds(
        IoctlCaller::Guest,
        ctl.guest_fd,
        nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
        A,
        Nvos64Parameters::SIZE,
        mem,
        &identity_fd_table,
    )?;
    assert_eq!(ret, 0);
    let mut out = vec![0u8; Nvos64Parameters::SIZE];
    mem.read_bytes(A, &mut out).unwrap();
    let parsed = Nvos64Parameters::from_bytes(&out).unwrap();
    Ok((parsed.h_object_new.0, parsed.status))
}

fn rm_control(
    proxy: &NvidiaProxy<SharedRm>,
    ctl: &PassthroughFd,
    mem: &AtomicGuestMemory,
    client: u32,
    object: u32,
    cmd: u32,
    params: &[u8],
) -> Result<(u32, Vec<u8>), PassthroughError> {
    let p = Nvos54Parameters {
        h_client: NvHandle(client),
        h_object: NvHandle(object),
        cmd,
        flags: 0,
        params: NvP64(if params.is_empty() { 0 } else { B }),
        params_size: params.len() as u32,
        status: 0,
    };
    mem.write_bytes(A, &p.to_bytes()).unwrap();
    if !params.is_empty() {
        mem.write_bytes(B, params).unwrap();
    }
    let ret = proxy.ioctl(
        IoctlCaller::Guest,
        ctl.guest_fd,
        nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE),
        A,
        Nvos54Parameters::SIZE,
        mem,
    )?;
    assert_eq!(ret, 0);
    let mut out = vec![0u8; Nvos54Parameters::SIZE];
    mem.read_bytes(A, &mut out).unwrap();
    let status = Nvos54Parameters::from_bytes(&out).unwrap().status;
    let mut body = vec![0u8; params.len()];
    if !params.is_empty() {
        mem.read_bytes(B, &mut body).unwrap();
    }
    Ok((status, body))
}

#[test]
fn two_mig_tenants_have_disjoint_inventory_nodes_and_device_cgroup_rules() {
    let root = TempDir::new("inventory");
    write_file(
        &root.path().join("proc/devices"),
        "Character devices:\n195 nvidia-frontend\n234 nvidia-caps\n509 nvidia-uvm\n",
    );
    write_file(
        &root.path().join("proc/driver/nvidia/version"),
        "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.196.11  Release Build\n",
    );
    write_file(
        &root
            .path()
            .join("proc/driver/nvidia/gpus/0000:13:00.0/information"),
        "Model: \t\t NVIDIA H100 80GB HBM3\n\
         GPU UUID: \t GPU-11111111-2222-3333-4444-555555555555\n\
         Bus Location: \t 0000:13:00.0\n\
         Device Minor: \t 0\n",
    );
    // Global admin capabilities that must NEVER be granted to any tenant.
    write_file(
        &root
            .path()
            .join("proc/driver/nvidia/capabilities/mig/config"),
        "DeviceFileMinor: 1\n",
    );
    write_file(
        &root
            .path()
            .join("proc/driver/nvidia/capabilities/mig/monitor"),
        "DeviceFileMinor: 2\n",
    );
    // Tenant A: gi1/ci0 -> cap12, cap13
    write_file(
        &root
            .path()
            .join("proc/driver/nvidia/capabilities/gpu0/mig/gi1/access"),
        "DeviceFileMinor: 12\n",
    );
    write_file(
        &root
            .path()
            .join("proc/driver/nvidia/capabilities/gpu0/mig/gi1/ci0/access"),
        "DeviceFileMinor: 13\n",
    );
    // Tenant B: gi2/ci0 -> cap21, cap22
    write_file(
        &root
            .path()
            .join("proc/driver/nvidia/capabilities/gpu0/mig/gi2/access"),
        "DeviceFileMinor: 21\n",
    );
    write_file(
        &root
            .path()
            .join("proc/driver/nvidia/capabilities/gpu0/mig/gi2/ci0/access"),
        "DeviceFileMinor: 22\n",
    );

    let inv = host_gpu_inventory(root.path()).unwrap();
    let nv = inv.nvidia.expect("nvidia host");

    let gpu_uuid = GpuUuid::from_bytes([
        0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x33, 0x33, 0x44, 0x44, 0x55, 0x55, 0x55, 0x55, 0x55,
        0x55,
    ]);
    let slot_a = GpuSlotKey::mig_slice(0, gpu_uuid, 1, 0);
    let slot_b = GpuSlotKey::mig_slice(0, gpu_uuid, 2, 0);

    // assignable_slots() must expose the two MIG slices and never a whole-GPU slot.
    let slots = nv.assignable_slots();
    assert_eq!(slots, vec![slot_a, slot_b]);

    let nodes_a = nv.broker_nodes(&[slot_a]).unwrap();
    let nodes_b = nv.broker_nodes(&[slot_b]).unwrap();

    let cap_minors = |nodes: &[rvisor_warden_gpu::inventory::DeviceNode]| -> Vec<u32> {
        let mut v: Vec<u32> = nodes
            .iter()
            .filter(|n| n.major == 234)
            .map(|n| n.minor)
            .collect();
        v.sort_unstable();
        v
    };
    assert_eq!(cap_minors(&nodes_a), vec![12, 13]);
    assert_eq!(cap_minors(&nodes_b), vec![21, 22]);

    // Neither tenant ever gets mig/config (1) or mig/monitor (2).
    for nodes in [&nodes_a, &nodes_b] {
        assert!(
            !nodes
                .iter()
                .any(|n| n.major == 234 && (n.minor == 1 || n.minor == 2))
        );
    }

    // On Linux, verify the resulting rvisor-warden-gpuio DeviceCgroup rules are disjoint.
    #[cfg(target_os = "linux")]
    {
        use rvisor_warden_gpuio::devcgroup::{ACCESS_READ, ACCESS_WRITE, DeviceRule};
        let to_rules = |nodes: &[rvisor_warden_gpu::inventory::DeviceNode]| -> Vec<DeviceRule> {
            nodes
                .iter()
                .map(|n| DeviceRule::char(n.major, n.minor, ACCESS_READ | ACCESS_WRITE))
                .collect()
        };
        let rules_a = to_rules(&nodes_a);
        let rules_b = to_rules(&nodes_b);
        assert!(
            rules_a
                .iter()
                .any(|r| r.major == Some(234) && r.minor == Some(12))
        );
        assert!(
            rules_a
                .iter()
                .any(|r| r.major == Some(234) && r.minor == Some(13))
        );
        assert!(
            !rules_a
                .iter()
                .any(|r| r.major == Some(234) && (r.minor == Some(21) || r.minor == Some(22)))
        );
        assert!(
            rules_b
                .iter()
                .any(|r| r.major == Some(234) && r.minor == Some(21))
        );
        assert!(
            rules_b
                .iter()
                .any(|r| r.major == Some(234) && r.minor == Some(22))
        );
        assert!(
            !rules_b
                .iter()
                .any(|r| r.major == Some(234) && (r.minor == Some(12) || r.minor == Some(13)))
        );
    }
}

#[test]
fn two_mig_tenants_are_strictly_isolated_across_rm_alloc_uuid_and_cap_fds() {
    let shared_driver = Arc::new(FakeRm::new());
    let caps = CapabilityMask::DEFAULT_COMPUTE.union(CapabilityMask::MIG);

    // Distinct from ASSIGNED.uuid ([0xAA; 16]) so we also verify host UUID never leaks.
    let uuid_a = [0xC1; 16];
    let uuid_b = [0xC2; 16];
    let proxy_a = NvidiaProxy::with_driver_version_str(
        SharedRm(shared_driver.clone()),
        vec![mig_host_config(1, 0, 12, 13, uuid_a)],
        caps,
        DRIVER_VERSION,
        false,
    )
    .unwrap();
    let proxy_b = NvidiaProxy::with_driver_version_str(
        SharedRm(shared_driver.clone()),
        vec![mig_host_config(2, 0, 21, 22, uuid_b)],
        caps,
        DRIVER_VERSION,
        false,
    )
    .unwrap();

    let mem_a = AtomicGuestMemory::new(MEM_BASE, MEM_LEN);
    let mem_b = AtomicGuestMemory::new(MEM_BASE, MEM_LEN);

    let ctl_a = proxy_a.open_ctl(2).unwrap();
    let gi_cap_a = proxy_a.open_mig_cap(12, 0).unwrap();
    let ci_cap_a = proxy_a.open_mig_cap(13, 0).unwrap();

    let ctl_b = proxy_b.open_ctl(2).unwrap();
    let gi_cap_b = proxy_b.open_mig_cap(21, 0).unwrap();
    let ci_cap_b = proxy_b.open_mig_cap(22, 0).unwrap();

    // 1. Neither tenant may open the sibling tenant's capability minor or admin caps.
    for forbidden in [1u32, 2, 21, 22] {
        assert!(matches!(
            proxy_a.open_mig_cap(forbidden, 0),
            Err(PassthroughError::DeviceNotAssigned(_))
        ));
    }
    for forbidden in [1u32, 2, 12, 13] {
        assert!(matches!(
            proxy_b.open_mig_cap(forbidden, 0),
            Err(PassthroughError::DeviceNotAssigned(_))
        ));
    }

    // 2. Both tenants subscribe to their own GI + CI slices and query their UUIDs.
    let setup_tenant = |proxy: &NvidiaProxy<SharedRm>,
                        ctl: &PassthroughFd,
                        mem: &AtomicGuestMemory,
                        gi_id: u32,
                        ci_id: u32,
                        gi_fd: GuestFd,
                        ci_fd: GuestFd,
                        expected_uuid: [u8; 16],
                        sibling_uuid: [u8; 16]|
     -> (u32, u32, u32) {
        let (client, st) = alloc_with_fds(proxy, ctl, mem, 0, 0, 0, 0, &[0; 4]).unwrap();
        assert_eq!(st, 0);
        // Query ID_INFO_V2 first so the proxy learns the host device_instance, as libcuda does.
        let vgpu = proxy.assigned_gpus()[0].virtual_gpu_id;
        let (st, _) = rm_control(
            proxy,
            ctl,
            mem,
            client,
            client,
            c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
            &Nv0000CtrlGpuGetIdInfoV2Params {
                gpu_id: vgpu,
                ..Default::default()
            }
            .to_bytes(),
        )
        .unwrap();
        assert_eq!(st, 0);
        let (_, st) = alloc_with_fds(
            proxy,
            ctl,
            mem,
            client,
            client,
            0x2001,
            c::NV01_DEVICE_0.raw(),
            &Nv0080AllocParameters {
                h_client_share: NvHandle(client),
                ..Default::default()
            }
            .to_bytes(),
        )
        .unwrap();
        assert_eq!(st, 0);
        let (_, st) = alloc_with_fds(
            proxy,
            ctl,
            mem,
            client,
            0x2001,
            0x3001,
            c::NV20_SUBDEVICE_0.raw(),
            &Nv2080AllocParameters::default().to_bytes(),
        )
        .unwrap();
        assert_eq!(st, 0);
        let (_, st) = alloc_with_fds(
            proxy,
            ctl,
            mem,
            client,
            0x3001,
            0x4001,
            c::AMPERE_SMC_PARTITION_REF.raw(),
            &Nvc637AllocationParameters {
                swizz_id: gi_id,
                cap_descriptor: u64::from(gi_fd.0),
            }
            .to_bytes(),
        )
        .unwrap();
        assert_eq!(st, 0);
        let (_, st) = alloc_with_fds(
            proxy,
            ctl,
            mem,
            client,
            0x4001,
            0x4002,
            c::AMPERE_SMC_EXEC_PARTITION_REF.raw(),
            &Nvc638AllocationParameters {
                exec_partition_id: ci_id,
                cap_descriptor: u64::from(ci_fd.0),
            }
            .to_bytes(),
        )
        .unwrap();
        assert_eq!(st, 0);

        let (st, gi_uuid_raw) = rm_control(
            proxy,
            ctl,
            mem,
            client,
            0x4001,
            c::NVC637_CTRL_CMD_GET_UUID,
            &Nvc637CtrlGetUuidParams::default().to_bytes(),
        )
        .unwrap();
        assert_eq!(st, 0);
        let gi_uuid = Nvc637CtrlGetUuidParams::from_bytes(&gi_uuid_raw).unwrap();
        assert_eq!(gi_uuid.uuid, expected_uuid);
        assert_ne!(gi_uuid.uuid, ASSIGNED.uuid);
        assert_ne!(gi_uuid.uuid, sibling_uuid);

        let (st, ci_uuid_raw) = rm_control(
            proxy,
            ctl,
            mem,
            client,
            0x4002,
            c::NVC638_CTRL_CMD_GET_UUID,
            &Nvc638CtrlGetUuidParams::default().to_bytes(),
        )
        .unwrap();
        assert_eq!(st, 0);
        let ci_uuid = Nvc638CtrlGetUuidParams::from_bytes(&ci_uuid_raw).unwrap();
        assert_eq!(ci_uuid.uuid, expected_uuid);
        assert_ne!(ci_uuid.uuid, ASSIGNED.uuid);
        assert_ne!(ci_uuid.uuid, sibling_uuid);

        (client, 0x3001, 0x4001)
    };

    let (client_a, sub_a, gi_ref_a) = setup_tenant(
        &proxy_a,
        &ctl_a,
        &mem_a,
        1,
        0,
        gi_cap_a.guest_fd,
        ci_cap_a.guest_fd,
        uuid_a,
        uuid_b,
    );
    let (client_b, _sub_b, _gi_ref_b) = setup_tenant(
        &proxy_b,
        &ctl_b,
        &mem_b,
        2,
        0,
        gi_cap_b.guest_fd,
        ci_cap_b.guest_fd,
        uuid_b,
        uuid_a,
    );

    // 3. Cross-tenant attacks from Tenant A must all fail closed before reaching RM.
    let before = shared_driver.seen.lock().unwrap().len();

    // 3a. Tenant A tries to subscribe to Tenant B's GI swizz_id (2).
    assert!(matches!(
        alloc_with_fds(
            &proxy_a,
            &ctl_a,
            &mem_a,
            client_a,
            sub_a,
            0x4099,
            c::AMPERE_SMC_PARTITION_REF.raw(),
            &Nvc637AllocationParameters {
                swizz_id: 2,
                cap_descriptor: u64::from(gi_cap_a.guest_fd.0),
            }
            .to_bytes(),
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // 3b. Tenant A tries to pass its CI cap FD where its GI cap FD is required.
    assert!(matches!(
        alloc_with_fds(
            &proxy_a,
            &ctl_a,
            &mem_a,
            client_a,
            sub_a,
            0x409A,
            c::AMPERE_SMC_PARTITION_REF.raw(),
            &Nvc637AllocationParameters {
                swizz_id: 1,
                cap_descriptor: u64::from(ci_cap_a.guest_fd.0),
            }
            .to_bytes(),
        ),
        Err(PassthroughError::ValidationFailed(_))
    ));

    // 3c. Tenant A tries to subscribe to a non-assigned CI exec_partition_id (1).
    assert!(matches!(
        alloc_with_fds(
            &proxy_a,
            &ctl_a,
            &mem_a,
            client_a,
            gi_ref_a,
            0x409B,
            c::AMPERE_SMC_EXEC_PARTITION_REF.raw(),
            &Nvc638AllocationParameters {
                exec_partition_id: 1,
                cap_descriptor: u64::from(ci_cap_a.guest_fd.0),
            }
            .to_bytes(),
        ),
        Err(PassthroughError::DeviceNotAssigned(_))
    ));

    // 3d. Tenant A tries to issue an RM control using Tenant B's root client handle.
    let (st_foreign_client, _) = rm_control(
        &proxy_a,
        &ctl_a,
        &mem_a,
        client_b,
        client_b,
        c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        &[0u8; 128],
    )
    .unwrap();
    assert_eq!(st_foreign_client, c::NV_ERR_INVALID_CLIENT);

    // 3e. Tenant A tries sibling-partition enumeration controls (must answer NOT_SUPPORTED).
    let abi = DriverAbi::for_version(DriverVersion::parse(DRIVER_VERSION).unwrap(), false).unwrap();
    let exec_get_len = abi
        .rm_control(c::NVC637_CTRL_CMD_EXEC_PARTITIONS_GET)
        .unwrap()
        .max_payload as usize;
    let (st_exec, _) = rm_control(
        &proxy_a,
        &ctl_a,
        &mem_a,
        client_a,
        gi_ref_a,
        c::NVC637_CTRL_CMD_EXEC_PARTITIONS_GET,
        &vec![0u8; exec_get_len],
    )
    .unwrap();
    assert_eq!(st_exec, c::NV_ERR_NOT_SUPPORTED);

    let active_part_len = abi
        .rm_control(c::NV2080_CTRL_CMD_GPU_GET_ACTIVE_PARTITION_IDS)
        .unwrap()
        .max_payload as usize;
    let (st_active, _) = rm_control(
        &proxy_a,
        &ctl_a,
        &mem_a,
        client_a,
        sub_a,
        c::NV2080_CTRL_CMD_GPU_GET_ACTIVE_PARTITION_IDS,
        &vec![0u8; active_part_len],
    )
    .unwrap();
    assert_eq!(st_active, c::NV_ERR_NOT_SUPPORTED);

    assert_eq!(
        shared_driver.seen.lock().unwrap().len(),
        before,
        "no cross-tenant MIG attack may ever reach the host driver"
    );
}

#[test]
fn native_mig_isolation_script_self_test() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/native_mig_isolation.sh");
    let out = Command::new("bash")
        .arg(&script)
        .arg("--self-test")
        .output()
        .expect("run native_mig_isolation.sh --self-test");
    assert!(
        out.status.success(),
        "native_mig_isolation.sh --self-test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
