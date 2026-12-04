#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! End-to-end scripted-broker integration tests for [`SandboxGpus::install_mappable`]
//! and [`InstalledSandboxGpus`] using a real `rvisor-warden-gpuio` [`BrokerServer`],
//! a mock [`DeviceRegistry`], and `rvisor-kernel-fs` [`Vfs`].

use std::collections::BTreeMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::init_host;
use rvisor_kernel_fs::{Filesystem, MemFs, MountFlags, Vfs, major, minor};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    NvIoctlCardInfo, NvMemoryAllocationParams, NvPciInfo, Nvc637AllocationParameters,
    Nvc638AllocationParameters, Nvc638CtrlGetUuidParams, Nvos00Parameters, Nvos21Parameters,
    Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{NvHandle, NvP64};
use rvisor_warden_gpu::chardev::{
    DeviceRegistry, NVIDIA_CTL_MINOR, NVIDIA_MAJOR, NVIDIA_UVM_MAJOR,
};
use rvisor_warden_gpu::inventory::parse_gpu_uuid;
use rvisor_warden_gpu::nvidia::{IoctlCaller, PciLocation};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::{AtomicGuestMemory, GuestMemory};
use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxGpus};
use rvisor_warden_gpuio::nv_query as rm;
use rvisor_warden_gpuio::{
    BrokerClient, BrokerConfig, BrokerServer, BrokerShutdownHandle, FnExecutor,
};

const DRIVER_VERSION: &str = "580.196.11";
const HOST_MINOR: u32 = 3;
const HOST_GPU_ID: u32 = 0x0000_0300;
const HOST_PCI_DOMAIN: u32 = 0;
const HOST_PCI_BUS: u8 = 0x03;
const HOST_PCI_SLOT: u8 = 0x00;
const HOST_PCI_FUNC: u8 = 0x00;
const HOST_PCI_VENDOR: u16 = 0x10DE;
const HOST_PCI_DEVICE: u16 = 0x2B85;
const HOST_UUID: &str = "GPU-01020304-0506-0708-090a-0b0c0d0e0f10";
const GUEST_UUID: &str = "GPU-a1a2a3a4-a5a6-a7a8-a9aa-abacadaeafb0";

const ARENA_STRIDE: u64 = 16 * 1024 * 1024;
const ARENA_BASE_START: u64 = 0x0000_3C00_0000_0000;

fn next_arena_base() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let idx = NEXT.fetch_add(1, Ordering::Relaxed);
    ARENA_BASE_START + idx * ARENA_STRIDE
}

fn init_test_host() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let registry = Arc::new(BackingRegistry::new());
        let host: &'static LinuxHost = Box::leak(Box::new(LinuxHost::with_registry(registry)));
        let _ = init_host(host);
    });
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct MockDeviceRegistry {
    next_id: AtomicU32,
    registered: Mutex<BTreeMap<u32, OwnedFd>>,
}

impl MockDeviceRegistry {
    fn new() -> Self {
        Self {
            next_id: AtomicU32::new(1),
            registered: Mutex::new(BTreeMap::new()),
        }
    }
}

impl DeviceRegistry for MockDeviceRegistry {
    fn register(&self, fd: OwnedFd) -> Result<u32, Errno> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.registered.lock().unwrap().insert(id, fd);
        Ok(id)
    }

    fn unregister(&self, device_id: u32) {
        self.registered.lock().unwrap().remove(&device_id);
    }
}

struct TestVfs {
    vfs: Arc<Vfs>,
    thread: RegisteredThread,
    fs_ctx: Handle<rvisor_kernel_core::kind::FsContext>,
    devfs: Arc<Filesystem>,
    _root: MemFs,
}

impl TestVfs {
    fn new() -> Self {
        init_test_host();
        let quiescence = QuiescenceDomain::new();
        let vfs = Vfs::new(Arc::clone(&quiescence)).expect("Vfs::new");
        let thread = quiescence.register();
        let root = MemFs::new(quiescence, &thread, Arc::clone(vfs.mem_store())).expect("MemFs");
        vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
            .expect("mount_root");
        let fs_ctx = vfs
            .create_root_fs_context(&thread, 0o022)
            .expect("create_root_fs_context");
        vfs.mkdir(&thread, fs_ctx, b"/dev", 0o755).expect("mkdir");
        let (devfs, _devpts) = vfs
            .mount_devfs(&thread, fs_ctx, b"/dev")
            .expect("mount_devfs");
        Self {
            vfs,
            thread,
            fs_ctx,
            devfs: devfs.filesystem(),
            _root: root,
        }
    }

    fn stat_dev(&self, path: &[u8]) -> Result<rvisor_kernel_fs::Stat, Errno> {
        self.vfs.stat(&self.thread, self.fs_ctx, path)
    }
}

struct ScriptedBroker {
    socket_path: PathBuf,
    dev_dir: PathBuf,
    shutdown: BrokerShutdownHandle,
    thread: Option<JoinHandle<()>>,
    /// Whether the card's node was open in the broker when the card table was read.
    pinned_at_table: Arc<AtomicBool>,
    _tmp: TempDir,
}

impl ScriptedBroker {
    fn start(card: Option<NvIoctlCardInfo>) -> Self {
        Self::with_uuid(card, parse_gpu_uuid(HOST_UUID).unwrap().0, 16, 0)
    }

    fn with_uuid(card: Option<NvIoctlCardInfo>, uuid: [u8; 16], len: u32, status: u32) -> Self {
        let tmp = TempDir::new("rvisor-sandbox-install");
        let dev_dir = tmp.0.join("dev");
        fs::create_dir_all(&dev_dir).expect("create fake dev dir");
        let dev_dir = fs::canonicalize(&dev_dir).expect("resolve fake dev dir");
        for node in ["nvidiactl", "nvidia-uvm", &format!("nvidia{HOST_MINOR}")] {
            fs::write(dev_dir.join(node), b"").expect("create fake dev node");
        }

        let socket_path = tmp.0.join("broker.sock");
        let mut cfg = BrokerConfig::new(&socket_path);
        cfg.arena_base = next_arena_base();
        cfg.arena_size = 2 * 1024 * 1024;
        cfg.allowed_prefixes = vec![dev_dir.clone()];

        let next_client = Arc::new(AtomicU32::new(0xC100_0001));
        let card_node = dev_dir.join(format!("nvidia{HOST_MINOR}"));
        let pinned_at_table = Arc::new(AtomicBool::new(false));
        let pinned = Arc::clone(&pinned_at_table);
        let executor = Arc::new(FnExecutor(move |raw_fd, request, block: &mut [u8]| {
            let nr = (request & 0xFF) as u32;
            match nr {
                c::NV_ESC_CARD_INFO => {
                    let on = fs::read_link(format!("/proc/self/fd/{raw_fd}")).map_err(|_| 25)?;
                    if !on.ends_with("nvidiactl") {
                        return Err(25);
                    }
                    pinned.store(node_is_open(&card_node), Ordering::Relaxed);
                    block.fill(0);
                    if let Some(card_info) = card {
                        let bytes = card_info.to_bytes();
                        if block.len() >= bytes.len() {
                            block[..bytes.len()].copy_from_slice(&bytes);
                        }
                    }
                    Ok(0)
                }
                c::NV_ESC_RM_ALLOC => {
                    if block.len() == Nvos21Parameters::SIZE {
                        let mut p = Nvos21Parameters::from_bytes(block).map_err(|_| 22)?;
                        if p.h_object_new.0 == 0 {
                            let h = next_client.fetch_add(1, Ordering::Relaxed);
                            p.h_object_new = NvHandle(h);
                            if p.h_root.0 == 0 {
                                p.h_root = NvHandle(h);
                                p.h_object_parent = NvHandle(h);
                            }
                        }
                        p.status = 0;
                        block.copy_from_slice(&p.to_bytes());
                    } else if block.len() == Nvos64Parameters::SIZE {
                        let mut p = Nvos64Parameters::from_bytes(block).map_err(|_| 22)?;
                        if p.h_object_new.0 == 0 {
                            let h = next_client.fetch_add(1, Ordering::Relaxed);
                            p.h_object_new = NvHandle(h);
                            if p.h_root.0 == 0 {
                                p.h_root = NvHandle(h);
                                p.h_object_parent = NvHandle(h);
                            }
                        }
                        p.status = 0;
                        block.copy_from_slice(&p.to_bytes());
                    }
                    Ok(0)
                }
                c::NV_ESC_RM_CONTROL => {
                    let at = rm::NVOS54_SIZE.next_multiple_of(64);
                    if block.len() != at + rm::GPU_UUID_PARAMS_SIZE
                        || block[8..12]
                            != rm::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID.to_le_bytes()
                        || block[at..at + 4] != HOST_GPU_ID.to_le_bytes()
                        || block[at + 4..at + 8] != (rm::UuidFormat::Binary as u32).to_le_bytes()
                    {
                        return Err(22);
                    }
                    block[28..32].copy_from_slice(&status.to_le_bytes());
                    block[at + 8..at + 24].copy_from_slice(&uuid);
                    block[at + 264..].copy_from_slice(&len.to_le_bytes());
                    Ok(0)
                }
                c::NV_ESC_RM_FREE => {
                    if block.len() == Nvos00Parameters::SIZE {
                        let mut p = Nvos00Parameters::from_bytes(block).map_err(|_| 22)?;
                        p.status = 0;
                        block.copy_from_slice(&p.to_bytes());
                    }
                    Ok(0)
                }
                _ => Ok(0),
            }
        }));

        let server = BrokerServer::bind_with_executor(cfg, executor).expect("bind BrokerServer");
        let shutdown = server.shutdown_handle();
        let thread = thread::spawn(move || {
            let _ = server.run();
        });
        Self {
            socket_path,
            dev_dir,
            shutdown,
            thread: Some(thread),
            pinned_at_table,
            _tmp: tmp,
        }
    }

    /// Whether the broker's thread has ended by itself without a panic and this process no
    /// longer has the card's node open.
    fn shut_down_alone(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(60);
        let done = |t: &Option<JoinHandle<()>>| t.as_ref().is_some_and(|t| t.is_finished());
        while !done(&self.thread) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        done(&self.thread)
            && self.thread.take().is_some_and(|t| t.join().is_ok())
            && !node_is_open(&self.dev_dir.join(format!("nvidia{HOST_MINOR}")))
    }
}

/// Whether this process, which runs the test's broker, has a descriptor on `node`.
fn node_is_open(node: &std::path::Path) -> bool {
    fs::read_dir("/proc/self/fd")
        .expect("list this process's descriptors")
        .map(|fd| fd.expect("read a descriptor entry").path())
        .any(|fd| match fs::read_link(&fd) {
            Ok(to) => to == node,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => panic!("read the link {}: {e}", fd.display()),
        })
}

impl Drop for ScriptedBroker {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn matching_card() -> NvIoctlCardInfo {
    NvIoctlCardInfo {
        valid: 1,
        pci_info: NvPciInfo {
            domain: HOST_PCI_DOMAIN,
            bus: HOST_PCI_BUS,
            slot: HOST_PCI_SLOT,
            function: HOST_PCI_FUNC,
            vendor_id: HOST_PCI_VENDOR,
            device_id: HOST_PCI_DEVICE,
        },
        gpu_id: HOST_GPU_ID,
        interrupt_line: 0,
        reg_address: 0,
        reg_size: 0,
        fb_address: 0,
        fb_size: 0,
        minor_number: HOST_MINOR,
        dev_name: [0; 10],
    }
}

fn nv_iowr(nr: u32, size: usize) -> u64 {
    (3u64 << 30) | ((size as u64) << 16) | (u64::from(c::NV_IOCTL_MAGIC) << 8) | u64::from(nr)
}

fn parse_sandbox(broker: &ScriptedBroker, extra_gpu_keys: &str) -> SandboxGpus {
    let mut spec = format!(
        "minor={HOST_MINOR},id={HOST_GPU_ID:#x},uuid={HOST_UUID},pci={HOST_PCI_DOMAIN:04x}:{HOST_PCI_BUS:02x}:{HOST_PCI_SLOT:02x}.{HOST_PCI_FUNC:x},pci-id={HOST_PCI_VENDOR:04x}:{HOST_PCI_DEVICE:04x},vram=34359738368,model=RTX"
    );
    if !extra_gpu_keys.is_empty() {
        spec.push(',');
        spec.push_str(extra_gpu_keys);
    }
    let mut flags = GpuFlags::default();
    flags
        .set("--gpu-broker", broker.socket_path.to_str().unwrap().into())
        .unwrap();
    flags
        .set("--nvidia-driver", DRIVER_VERSION.to_owned())
        .unwrap();
    flags
        .set("--nvidia-dev-dir", broker.dev_dir.to_str().unwrap().into())
        .unwrap();
    flags.set("--nvidia-gpu", spec).unwrap();
    flags.resolve().unwrap().unwrap()
}

#[test]
fn install_mappable_attaches_validates_installs_and_tracks_bytes() {
    let broker = ScriptedBroker::start(Some(matching_card()));
    let sandbox = parse_sandbox(
        &broker,
        &format!("guest-uuid={GUEST_UUID},guest-pci=0000:00:04.0"),
    );
    let tvfs = TestVfs::new();
    let registry = Arc::new(MockDeviceRegistry::new());

    let installed = sandbox
        .install_mappable(&tvfs.vfs, &tvfs.thread, &tvfs.devfs, registry)
        .expect("install_mappable must succeed");

    // Device nodes exist in devfs with expected virtual majors/minors.
    let ctl_stat = tvfs.stat_dev(b"/dev/nvidiactl").expect("/dev/nvidiactl");
    assert_eq!(
        (major(ctl_stat.rdev), minor(ctl_stat.rdev)),
        (NVIDIA_MAJOR, NVIDIA_CTL_MINOR)
    );
    let gpu_stat = tvfs.stat_dev(b"/dev/nvidia0").expect("/dev/nvidia0");
    assert_eq!(
        (major(gpu_stat.rdev), minor(gpu_stat.rdev)),
        (NVIDIA_MAJOR, 0)
    );
    let uvm_stat = tvfs.stat_dev(b"/dev/nvidia-uvm").expect("/dev/nvidia-uvm");
    assert_eq!(
        (major(uvm_stat.rdev), minor(uvm_stat.rdev)),
        (NVIDIA_UVM_MAJOR, 0)
    );

    // Live proxy handle & guest-uuid / guest-pci propagation.
    assert!(installed.dxg_proxy().is_none());
    let proxy = installed.nvidia_proxy().expect("NVIDIA proxy handle");
    assert_eq!(installed.is_checkpointable(), Ok(()));
    assert_eq!(installed.tracked_gpu_bytes(), 0);
    assert_eq!(proxy.tracked_gpu_bytes(), 0);

    let assigned = &proxy.assigned_gpus()[0];
    assert_eq!(assigned.visible_uuid(), parse_gpu_uuid(GUEST_UUID).unwrap());
    assert_eq!(assigned.guest_uuid, parse_gpu_uuid(GUEST_UUID).unwrap());
    assert_eq!(
        assigned.guest_pci,
        Some(PciLocation {
            domain: 0,
            bus: 0,
            slot: 4,
            function: 0,
        })
    );

    // Exercise real RM allocation + free through the installed proxy and verify
    // tracked_gpu_bytes() reflects the allocation and returns to 0 after RM_FREE.
    let ctl = proxy.open_ctl(2).expect("open_ctl");
    let mem = AtomicGuestMemory::new(0x1000_0000, 64 * 1024);
    let param_addr = 0x1000_0000u64;
    let nested_addr = 0x1000_1000u64;

    // 1. Allocate root client.
    let root_req = Nvos21Parameters {
        h_class: c::NV01_ROOT_CLIENT.raw(),
        ..Default::default()
    };
    mem.write_bytes(param_addr, &root_req.to_bytes()).unwrap();
    assert_eq!(
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                nv_iowr(c::NV_ESC_RM_ALLOC, Nvos21Parameters::SIZE),
                param_addr,
                Nvos21Parameters::SIZE,
                &mem,
            )
            .expect("alloc root client"),
        0
    );
    let mut root_out_bytes = [0u8; Nvos21Parameters::SIZE];
    mem.read_bytes(param_addr, &mut root_out_bytes).unwrap();
    let client = Nvos21Parameters::from_bytes(&root_out_bytes)
        .unwrap()
        .h_object_new
        .0;
    assert_ne!(client, 0);

    // 2. Register device 0 under client in the object tree.
    let device = 0xD000_0001u32;
    proxy.with_object_tree_mut(|t| {
        t.alloc_object(
            RmClientHandle(client),
            RmObjectHandle(client),
            RmObjectHandle(device),
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .expect("register device");
    });

    // 3. Allocate 64 MiB of local device VRAM (`NV_MEMORY_LOCAL_USER`).
    let alloc_bytes: u64 = 64 * 1024 * 1024;
    let vram_handle = 0x5000_0001u32;
    let mem_params = NvMemoryAllocationParams {
        owner: client,
        size: alloc_bytes,
        alignment: 4096,
        limit: alloc_bytes - 1,
        ..Default::default()
    };
    mem.write_bytes(nested_addr, &mem_params.to_bytes())
        .unwrap();
    let alloc_req = Nvos64Parameters {
        h_root: NvHandle(client),
        h_object_parent: NvHandle(device),
        h_object_new: NvHandle(vram_handle),
        h_class: c::NV01_MEMORY_LOCAL_USER.raw(),
        p_alloc_parms: NvP64(nested_addr),
        p_rights_requested: NvP64(0),
        params_size: NvMemoryAllocationParams::SIZE as u32,
        flags: 0,
        status: 0,
    };
    mem.write_bytes(param_addr, &alloc_req.to_bytes()).unwrap();
    assert_eq!(
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                param_addr,
                Nvos64Parameters::SIZE,
                &mem,
            )
            .expect("alloc VRAM"),
        0
    );
    assert_eq!(installed.tracked_gpu_bytes(), alloc_bytes);
    assert_eq!(proxy.tracked_gpu_bytes(), alloc_bytes);

    // 4. Free the VRAM object via NV_ESC_RM_FREE -> tracked bytes drop to 0.
    let free_req = Nvos00Parameters {
        h_root: NvHandle(client),
        h_object_parent: NvHandle(device),
        h_object_old: NvHandle(vram_handle),
        status: 0,
    };
    mem.write_bytes(param_addr, &free_req.to_bytes()).unwrap();
    assert_eq!(
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE),
                param_addr,
                Nvos00Parameters::SIZE,
                &mem,
            )
            .expect("free VRAM"),
        0
    );
    assert_eq!(installed.tracked_gpu_bytes(), 0);
    assert_eq!(proxy.tracked_gpu_bytes(), 0);

    // 5. Re-allocate and close the control FD -> cascade teardown returns bytes to 0.
    mem.write_bytes(param_addr, &alloc_req.to_bytes()).unwrap();
    assert_eq!(
        proxy
            .ioctl(
                IoctlCaller::Guest,
                ctl.guest_fd,
                nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE),
                param_addr,
                Nvos64Parameters::SIZE,
                &mem,
            )
            .expect("re-alloc VRAM"),
        0
    );
    assert_eq!(installed.tracked_gpu_bytes(), alloc_bytes);
    proxy.close_fd(ctl.guest_fd).expect("close_fd");
    assert_eq!(installed.tracked_gpu_bytes(), 0);

    let observer = BrokerClient::attach_standby(&broker.socket_path).unwrap();
    let fds = observer.get_state().unwrap().fds;
    assert_eq!(fds.len(), 1);
    let client = proxy.passthrough().broker().client();
    let pin = client.export_fd(fds[0].fd).unwrap();
    use std::os::fd::AsRawFd;
    assert_eq!(
        fs::read_link(format!("/proc/self/fd/{}", pin.as_raw_fd())).unwrap(),
        broker.dev_dir.join(format!("nvidia{HOST_MINOR}"))
    );
    drop(pin);
    assert!(broker.pinned_at_table.load(Ordering::Relaxed));
    drop(installed);
    drop(tvfs);
    assert_eq!(observer.get_state().unwrap().fds, fds);
}

#[test]
fn the_card_pin_outlives_a_handover_to_a_standby() {
    use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;

    let broker = ScriptedBroker::start(Some(matching_card()));
    let tvfs = TestVfs::new();
    let installed = parse_sandbox(&broker, "")
        .install_mappable(
            &tvfs.vfs,
            &tvfs.thread,
            &tvfs.devfs,
            Arc::new(MockDeviceRegistry::new()),
        )
        .unwrap();
    let green = GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap();
    let fds = green.get_state().unwrap().fds;
    assert_eq!(fds.len(), 1);
    green.commit_active().unwrap();
    installed.abandon_broker();
    drop(installed);
    drop(tvfs);
    assert_eq!(green.get_state().unwrap().fds, fds);
    assert!(node_is_open(
        &broker.dev_dir.join(format!("nvidia{HOST_MINOR}"))
    ));
}

#[test]
fn card_table_mismatch_leaves_zero_device_nodes() {
    let mut wrong_card = matching_card();
    wrong_card.gpu_id = 0x0000_9999; // Does not match HOST_GPU_ID.
    let mut broker = ScriptedBroker::start(Some(wrong_card));
    let sandbox = parse_sandbox(&broker, "");
    let tvfs = TestVfs::new();
    let registry = Arc::new(MockDeviceRegistry::new());

    let err = sandbox
        .install_mappable(&tvfs.vfs, &tvfs.thread, &tvfs.devfs, registry)
        .err()
        .expect("mismatched card table must fail");
    assert!(
        err.contains("the driver lists no card"),
        "unexpected error: {err}"
    );
    assert!(broker.pinned_at_table.load(Ordering::Relaxed));
    assert!(broker.shut_down_alone());

    for path in [
        b"/dev/nvidiactl".as_slice(),
        b"/dev/nvidia0",
        b"/dev/nvidia-uvm",
    ] {
        assert!(
            tvfs.stat_dev(path).is_err(),
            "device node {} must not exist after failed install",
            String::from_utf8_lossy(path)
        );
    }
}

#[test]
fn uuid_mismatch_short_reply_and_failed_control_refuse_the_start() {
    for (len, status, message) in [
        (16, 0, GUEST_UUID),
        (8, 0, "driver UUID of 8 bytes"),
        (16, 0x42, "RM_CONTROL status 0x42"),
    ] {
        let uuid = parse_gpu_uuid(GUEST_UUID).unwrap().0;
        let mut broker = ScriptedBroker::with_uuid(Some(matching_card()), uuid, len, status);
        let tvfs = TestVfs::new();
        let err = parse_sandbox(&broker, "")
            .install(&tvfs.vfs, &tvfs.thread, &tvfs.devfs)
            .unwrap_err();
        for want in ["minor 3", HOST_UUID, message] {
            assert!(err.contains(want), "{err}");
        }
        for path in [
            b"/dev/nvidiactl".as_slice(),
            b"/dev/nvidia0",
            b"/dev/nvidia-uvm",
        ] {
            assert!(tvfs.stat_dev(path).is_err());
        }
        assert!(broker.shut_down_alone());
    }
}

#[test]
fn mig_slice_makes_installed_sandbox_non_checkpointable() {
    let broker = ScriptedBroker::start(Some(matching_card()));
    let sandbox = parse_sandbox(&broker, "mig=1:0");
    let tvfs = TestVfs::new();
    let registry = Arc::new(MockDeviceRegistry::new());

    let installed = sandbox
        .install_mappable(&tvfs.vfs, &tvfs.thread, &tvfs.devfs, registry)
        .expect("install_mappable with MIG slice");
    let proxy = installed.nvidia_proxy().expect("NVIDIA proxy");
    assert!(proxy.has_mig_assignment());
    // Without verified mig-caps, CapabilityMask::MIG stays disabled and sentinel cap 0 is refused.
    assert!(proxy.open_mig_cap(0, 0).is_err());
    let reason = installed
        .is_checkpointable()
        .expect_err("MIG slice must refuse checkpointing");
    assert!(
        reason.to_ascii_lowercase().contains("mig"),
        "expected MIG reason, got: {reason}"
    );
}

#[test]
fn partial_devfs_conflict_rolls_back_nodes_and_vfs_file_ops() {
    let broker = ScriptedBroker::start(Some(matching_card()));
    let sandbox = parse_sandbox(&broker, "");
    let tvfs = TestVfs::new();
    let registry: Arc<dyn DeviceRegistry> = Arc::new(MockDeviceRegistry::new());

    // Pre-create /dev/nvidia0 so install_mappable succeeds on /dev/nvidiactl
    // and /dev/nvidia-uvm and then fails on /dev/nvidia0.
    let spec = rvisor_kernel_fs::CreateInodeSpec::char_dev(
        0o666,
        0,
        rvisor_warden_gpu::chardev::NVIDIA_FILE_KIND,
        0,
    );
    tvfs.devfs
        .create_entry(
            &tvfs.thread,
            tvfs.devfs.root_dentry(),
            b"nvidia0",
            &spec,
            false,
        )
        .expect("seed conflicting /dev/nvidia0");

    let err = sandbox
        .install_mappable(&tvfs.vfs, &tvfs.thread, &tvfs.devfs, Arc::clone(&registry))
        .err()
        .expect("conflicting /dev/nvidia0 must fail install_mappable");
    assert!(
        err.contains("cannot create NVIDIA device files") && err.contains("17"),
        "expected EEXIST (Errno(17)) error on pre-existing /dev/nvidia0, got: {err}"
    );

    // Earlier nodes must have been rolled back; the pre-existing /dev/nvidia0 remains.
    assert!(tvfs.stat_dev(b"/dev/nvidiactl").is_err());
    assert!(tvfs.stat_dev(b"/dev/nvidia-uvm").is_err());
    assert!(tvfs.stat_dev(b"/dev/nvidia0").is_ok());

    // Removing the conflicting node and retrying on the SAME Vfs must succeed
    // (proving NVIDIA_FILE_KIND was not left registered on the failed install).
    tvfs.devfs
        .unlink(&tvfs.thread, tvfs.devfs.root_dentry(), b"nvidia0")
        .expect("remove conflicting /dev/nvidia0");
    let broker2 = ScriptedBroker::start(Some(matching_card()));
    let sandbox2 = parse_sandbox(&broker2, "");
    let installed = sandbox2
        .install_mappable(&tvfs.vfs, &tvfs.thread, &tvfs.devfs, registry)
        .expect("retry install_mappable after removing conflict must succeed");
    assert!(tvfs.stat_dev(b"/dev/nvidiactl").is_ok());
    assert!(tvfs.stat_dev(b"/dev/nvidia-uvm").is_ok());
    assert!(tvfs.stat_dev(b"/dev/nvidia0").is_ok());
    drop(installed);
}

const MIG_CI_UUID: &str = "MIG-c1c2c3c4-c5c6-c7c8-c9ca-cbcccdcecfd0";
const WRONG_MIG_CI_UUID: &str = "MIG-d1d2d3d4-d5d6-d7d8-d9da-dbdcdddedfe0";
/// NVIDIA `NV_ERR_INSUFFICIENT_PERMISSIONS` (`nvstatuscodes.h`).
const NV_ERR_INSUFFICIENT_PERMISSIONS: u32 = 0x28;

#[derive(Clone)]
struct MigScript {
    gi_id: u32,
    ci_id: u32,
    gi_cap_minor: u32,
    ci_cap_minor: u32,
    create_cap_nodes: bool,
    mig_mode_val: u32,
    gi_alloc_status: u32,
    ci_alloc_status: u32,
    ci_uuid_bytes: [u8; 16],
    ci_uuid_str: Option<String>,
    ci_uuid_status: u32,
}

impl MigScript {
    fn matching() -> Self {
        let uuid = parse_gpu_uuid(&MIG_CI_UUID.replacen("MIG-", "GPU-", 1)).unwrap();
        Self {
            gi_id: 1,
            ci_id: 0,
            gi_cap_minor: 12,
            ci_cap_minor: 13,
            create_cap_nodes: true,
            mig_mode_val: 1, // MigMode::Enabled
            gi_alloc_status: 0,
            ci_alloc_status: 0,
            ci_uuid_bytes: uuid.0,
            ci_uuid_str: Some(MIG_CI_UUID.to_owned()),
            ci_uuid_status: 0,
        }
    }
}

struct MigScriptedBroker {
    socket_path: PathBuf,
    dev_dir: PathBuf,
    shutdown: BrokerShutdownHandle,
    thread: Option<JoinHandle<()>>,
    gi_cap_verified: Arc<AtomicBool>,
    ci_cap_verified: Arc<AtomicBool>,
    _tmp: TempDir,
}

impl MigScriptedBroker {
    fn start(script: MigScript) -> Self {
        let tmp = TempDir::new("rvisor-sandbox-mig-install");
        let dev_dir = tmp.0.join("dev");
        fs::create_dir_all(dev_dir.join("nvidia-caps")).expect("create fake dev dir");
        let dev_dir = fs::canonicalize(&dev_dir).expect("resolve fake dev dir");
        for node in ["nvidiactl", "nvidia-uvm", &format!("nvidia{HOST_MINOR}")] {
            fs::write(dev_dir.join(node), b"").expect("create fake dev node");
        }
        let gi_cap_path = dev_dir
            .join("nvidia-caps")
            .join(format!("nvidia-cap{}", script.gi_cap_minor));
        let ci_cap_path = dev_dir
            .join("nvidia-caps")
            .join(format!("nvidia-cap{}", script.ci_cap_minor));
        if script.create_cap_nodes {
            fs::write(&gi_cap_path, b"").expect("create fake gi cap node");
            fs::write(&ci_cap_path, b"").expect("create fake ci cap node");
        }

        let socket_path = tmp.0.join("broker.sock");
        let mut cfg = BrokerConfig::new(&socket_path);
        cfg.arena_base = next_arena_base();
        cfg.arena_size = 2 * 1024 * 1024;
        cfg.allowed_prefixes = vec![dev_dir.clone()];

        let gi_cap_verified = Arc::new(AtomicBool::new(false));
        let ci_cap_verified = Arc::new(AtomicBool::new(false));
        let gi_verified_flag = Arc::clone(&gi_cap_verified);
        let ci_verified_flag = Arc::clone(&ci_cap_verified);
        let next_client = Arc::new(AtomicU32::new(0xC200_0001));
        let host_uuid = parse_gpu_uuid(HOST_UUID).unwrap().0;
        let card = matching_card();

        let executor = Arc::new(FnExecutor(move |_raw_fd, request, block: &mut [u8]| {
            let nr = (request & 0xFF) as u32;
            match nr {
                c::NV_ESC_CARD_INFO => {
                    block.fill(0);
                    let bytes = card.to_bytes();
                    block[..bytes.len()].copy_from_slice(&bytes);
                    Ok(0)
                }
                c::NV_ESC_RM_ALLOC => {
                    let mut p = Nvos64Parameters::from_bytes(&block[..Nvos64Parameters::SIZE])
                        .map_err(|_| 22)?;
                    let nested_at = Nvos64Parameters::SIZE.next_multiple_of(64);
                    if p.h_class == rm::NV01_ROOT_CLIENT {
                        let h = next_client.fetch_add(1, Ordering::Relaxed);
                        p.h_object_new = NvHandle(h);
                        p.status = 0;
                    } else if p.h_class == rm::NV01_DEVICE_0 || p.h_class == rm::NV20_SUBDEVICE_0 {
                        p.status = 0;
                    } else if p.h_class == c::AMPERE_SMC_PARTITION_REF.raw() {
                        let n = Nvc637AllocationParameters::from_bytes(&block[nested_at..])
                            .map_err(|_| 22)?;
                        let cap_raw = i32::try_from(n.cap_descriptor).map_err(|_| 22)?;
                        let cap_link =
                            fs::read_link(format!("/proc/self/fd/{cap_raw}")).map_err(|_| 9)?;
                        if cap_link != gi_cap_path || n.swizz_id != script.gi_id {
                            p.status = NV_ERR_INSUFFICIENT_PERMISSIONS;
                        } else {
                            gi_verified_flag.store(true, Ordering::Relaxed);
                            p.status = script.gi_alloc_status;
                        }
                    } else if p.h_class == c::AMPERE_SMC_EXEC_PARTITION_REF.raw() {
                        let n = Nvc638AllocationParameters::from_bytes(&block[nested_at..])
                            .map_err(|_| 22)?;
                        let cap_raw = i32::try_from(n.cap_descriptor).map_err(|_| 22)?;
                        let cap_link =
                            fs::read_link(format!("/proc/self/fd/{cap_raw}")).map_err(|_| 9)?;
                        if cap_link != ci_cap_path || n.exec_partition_id != script.ci_id {
                            p.status = NV_ERR_INSUFFICIENT_PERMISSIONS;
                        } else {
                            ci_verified_flag.store(true, Ordering::Relaxed);
                            p.status = script.ci_alloc_status;
                        }
                    } else {
                        return Err(25);
                    }
                    block[..Nvos64Parameters::SIZE].copy_from_slice(&p.to_bytes());
                    Ok(0)
                }
                c::NV_ESC_RM_CONTROL => {
                    let at = rm::NVOS54_SIZE.next_multiple_of(64);
                    let cmd = u32::from_le_bytes(block[8..12].try_into().unwrap());
                    match cmd {
                        rm::NV0000_CTRL_CMD_GPU_GET_UUID_FROM_GPU_ID => {
                            block[28..32].copy_from_slice(&0u32.to_le_bytes());
                            block[at + 8..at + 24].copy_from_slice(&host_uuid);
                            block[at + 264..at + 268].copy_from_slice(&16u32.to_le_bytes());
                            Ok(0)
                        }
                        rm::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 => {
                            if block[at..at + 4] != HOST_GPU_ID.to_le_bytes() {
                                return Err(22);
                            }
                            block[28..32].copy_from_slice(&0u32.to_le_bytes());
                            // deviceInstance = 0, subDeviceInstance = 0
                            block[at + 8..at + 16].fill(0);
                            Ok(0)
                        }
                        rm::NV2080_CTRL_CMD_GPU_GET_INFO_V2 => {
                            // Accept 580-byte or 564-byte size (simulate 580 driver rejecting 580/588 and accepting 564).
                            let params_size =
                                u32::from_le_bytes(block[24..28].try_into().unwrap()) as usize;
                            if params_size != 564 {
                                block[28..32].copy_from_slice(&0x1fu32.to_le_bytes());
                                return Ok(0);
                            }
                            block[28..32].copy_from_slice(&0u32.to_le_bytes());
                            block[at + 8..at + 12]
                                .copy_from_slice(&script.mig_mode_val.to_le_bytes());
                            Ok(0)
                        }
                        c::NVC638_CTRL_CMD_GET_UUID => {
                            block[28..32].copy_from_slice(&script.ci_uuid_status.to_le_bytes());
                            let mut reply = Nvc638CtrlGetUuidParams {
                                uuid: script.ci_uuid_bytes,
                                uuid_str: [0u8; 41],
                            };
                            if let Some(s) = &script.ci_uuid_str {
                                let b = s.as_bytes();
                                let n = b.len().min(reply.uuid_str.len());
                                reply.uuid_str[..n].copy_from_slice(&b[..n]);
                            }
                            reply
                                .write_bytes(&mut block[at..at + Nvc638CtrlGetUuidParams::SIZE])
                                .map_err(|_| 22)?;
                            Ok(0)
                        }
                        _ => Err(25),
                    }
                }
                c::NV_ESC_RM_FREE => {
                    if block.len() == Nvos00Parameters::SIZE {
                        let mut p = Nvos00Parameters::from_bytes(block).map_err(|_| 22)?;
                        p.status = 0;
                        block.copy_from_slice(&p.to_bytes());
                    }
                    Ok(0)
                }
                _ => Ok(0),
            }
        }));

        let server =
            BrokerServer::bind_with_executor(cfg, executor).expect("bind MigScriptedBroker");
        let shutdown = server.shutdown_handle();
        let thread = thread::spawn(move || {
            let _ = server.run();
        });
        Self {
            socket_path,
            dev_dir,
            shutdown,
            thread: Some(thread),
            gi_cap_verified,
            ci_cap_verified,
            _tmp: tmp,
        }
    }

    fn shut_down_alone(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(60);
        let done = |t: &Option<JoinHandle<()>>| t.as_ref().is_some_and(|t| t.is_finished());
        while !done(&self.thread) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        done(&self.thread)
            && self.thread.take().is_some_and(|t| t.join().is_ok())
            && !node_is_open(&self.dev_dir.join(format!("nvidia{HOST_MINOR}")))
    }
}

impl Drop for MigScriptedBroker {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn parse_mig_sandbox(broker: &MigScriptedBroker, extra_gpu_keys: &str) -> SandboxGpus {
    let spec = format!(
        "minor={HOST_MINOR},id={HOST_GPU_ID:#x},uuid={HOST_UUID},pci={HOST_PCI_DOMAIN:04x}:{HOST_PCI_BUS:02x}:{HOST_PCI_SLOT:02x}.{HOST_PCI_FUNC:x},pci-id={HOST_PCI_VENDOR:04x}:{HOST_PCI_DEVICE:04x},vram=10737418240,model=H100,{extra_gpu_keys}"
    );
    let mut flags = GpuFlags::default();
    flags
        .set("--gpu-broker", broker.socket_path.to_str().unwrap().into())
        .unwrap();
    flags
        .set("--nvidia-driver", DRIVER_VERSION.to_owned())
        .unwrap();
    flags
        .set("--nvidia-dev-dir", broker.dev_dir.to_str().unwrap().into())
        .unwrap();
    flags.set("--nvidia-gpu", spec).unwrap();
    flags.resolve().unwrap().unwrap()
}

#[test]
fn mig_slice_identity_is_verified_pinned_and_survives_handover() {
    use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;

    let broker = MigScriptedBroker::start(MigScript::matching());
    let sandbox = parse_mig_sandbox(&broker, &format!("mig=1:0:{MIG_CI_UUID},mig-caps=12:13"));
    let tvfs = TestVfs::new();
    let registry = Arc::new(MockDeviceRegistry::new());

    let installed = sandbox
        .install_mappable(&tvfs.vfs, &tvfs.thread, &tvfs.devfs, registry)
        .expect("MIG slice install with matching caps and UUID must succeed");

    assert!(broker.gi_cap_verified.load(Ordering::Relaxed));
    assert!(broker.ci_cap_verified.load(Ordering::Relaxed));

    // Proxy has CapabilityMask::MIG enabled and allows only the assigned capability minors.
    let proxy = installed.nvidia_proxy().expect("NVIDIA proxy");
    let gi_fd = proxy.open_mig_cap(12, 0).expect("open assigned gi cap");
    let ci_fd = proxy.open_mig_cap(13, 0).expect("open assigned ci cap");
    proxy.close_fd(gi_fd.guest_fd).unwrap();
    proxy.close_fd(ci_fd.guest_fd).unwrap();
    assert!(proxy.open_mig_cap(0, 0).is_err());
    assert!(proxy.open_mig_cap(99, 0).is_err());

    // Broker holds 4 pinned descriptors: nvidia3, nvidia-cap12, nvidia-cap13, and nvidiactl
    // (holding the live GI/CI RM subscription refcount pin).
    let green = GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap();
    let fds = green.get_state().unwrap().fds;
    assert_eq!(fds.len(), 4, "expected 4 pinned descriptors, got {fds:?}");

    // All 4 pinned descriptors survive blue-green warden handover.
    green.commit_active().unwrap();
    installed.abandon_broker();
    drop(installed);
    drop(tvfs);
    assert_eq!(green.get_state().unwrap().fds, fds);
    assert!(node_is_open(
        &broker.dev_dir.join(format!("nvidia{HOST_MINOR}"))
    ));
    assert!(node_is_open(
        &broker.dev_dir.join("nvidia-caps/nvidia-cap12")
    ));
    assert!(node_is_open(
        &broker.dev_dir.join("nvidia-caps/nvidia-cap13")
    ));
    assert!(node_is_open(&broker.dev_dir.join("nvidiactl")));
}

#[test]
fn mig_slice_identity_refusal_paths_leave_zero_nodes_and_close_broker() {
    let with_uuid = format!("mig=1:0:{MIG_CI_UUID},mig-caps=12:13");
    let without_uuid = "mig=1:0,mig-caps=12:13";
    let cases: [(&str, MigScript, &str, &str); 7] = [
        (
            "mig mode disabled",
            MigScript {
                mig_mode_val: 2,
                ..MigScript::matching()
            },
            &with_uuid,
            "driver MIG mode is Disabled, expected Enabled",
        ),
        (
            "gi cap alloc refused",
            MigScript {
                gi_alloc_status: NV_ERR_INSUFFICIENT_PERMISSIONS,
                ..MigScript::matching()
            },
            &with_uuid,
            "AMPERE_SMC_PARTITION_REF (cap 12)",
        ),
        (
            "ci cap alloc refused",
            MigScript {
                ci_alloc_status: NV_ERR_INSUFFICIENT_PERMISSIONS,
                ..MigScript::matching()
            },
            &with_uuid,
            "AMPERE_SMC_EXEC_PARTITION_REF (cap 13)",
        ),
        (
            "wrong ci uuid",
            MigScript {
                ci_uuid_bytes: parse_gpu_uuid(&WRONG_MIG_CI_UUID.replacen("MIG-", "GPU-", 1))
                    .unwrap()
                    .0,
                ci_uuid_str: Some(WRONG_MIG_CI_UUID.to_owned()),
                ..MigScript::matching()
            },
            &with_uuid,
            WRONG_MIG_CI_UUID,
        ),
        (
            "all-zero ci uuid",
            MigScript {
                ci_uuid_bytes: [0u8; 16],
                ci_uuid_str: None,
                ..MigScript::matching()
            },
            without_uuid,
            "returned all-zero UUID",
        ),
        (
            "inconsistent ci uuid_str",
            MigScript {
                ci_uuid_str: Some(WRONG_MIG_CI_UUID.to_owned()),
                ..MigScript::matching()
            },
            without_uuid,
            "disagrees with binary",
        ),
        (
            "missing cap node",
            MigScript {
                create_cap_nodes: false,
                ..MigScript::matching()
            },
            without_uuid,
            "nvidia-caps/nvidia-cap12",
        ),
    ];

    for (label, script, extra, want) in cases {
        let mut broker = MigScriptedBroker::start(script);
        let tvfs = TestVfs::new();
        let err = parse_mig_sandbox(&broker, extra)
            .install(&tvfs.vfs, &tvfs.thread, &tvfs.devfs)
            .expect_err(label);
        assert!(
            err.contains(want),
            "case `{label}`: `{err}` did not contain `{want}`"
        );
        for path in [
            b"/dev/nvidiactl".as_slice(),
            b"/dev/nvidia0",
            b"/dev/nvidia-uvm",
        ] {
            assert!(
                tvfs.stat_dev(path).is_err(),
                "case `{label}` left guest node {}",
                String::from_utf8_lossy(path)
            );
        }
        assert!(broker.shut_down_alone(), "case `{label}` leaked broker/fds");
    }
}

/// Live-hardware verification gated by `RVISOR_REQUIRE_NVIDIA=1`: exercises real
/// `BrokerServer::bind` with `require_char_devices = true` and `SandboxGpus::install`
/// against a real NVIDIA GPU (`/dev/nvidiactl`, `/dev/nvidia<minor>`), verifying both
/// the matching-card pass path and the wrong-UUID refusal path on live hardware.
#[test]
fn live_nvidia_card_identity_pass_and_wrong_uuid_refusal() {
    if std::env::var_os("RVISOR_REQUIRE_NVIDIA").is_none_or(|v| v != "1") {
        eprintln!(
            "skipping live_nvidia_card_identity_pass_and_wrong_uuid_refusal (RVISOR_REQUIRE_NVIDIA != 1)"
        );
        return;
    }

    let mut inv = rvisor_warden_gpu::inventory::host_gpu_inventory(std::path::Path::new("/"))
        .expect("host_gpu_inventory")
        .nvidia
        .expect("RVISOR_REQUIRE_NVIDIA=1 requires an NVIDIA host");
    let matched = inv
        .populate_driver_details()
        .expect("populate_driver_details");
    assert!(matched >= 1, "expected at least 1 driver-matched GPU");
    let gpu = inv
        .gpus
        .iter()
        .find(|g| !g.excluded && g.uuid.is_some() && g.rm_gpu_id.is_some())
        .expect("expected an assignable NVIDIA GPU with UUID and RM id");
    let real_uuid = gpu.uuid.unwrap();
    let rm_gpu_id = gpu.rm_gpu_id.unwrap();
    let minor = gpu.device.minor;

    let start_real_broker = |tmp: &TempDir, name: &str| {
        let sock = tmp.0.join(name);
        let mut cfg = BrokerConfig::new(&sock);
        cfg.arena_base = next_arena_base();
        cfg.arena_size = 2 * 1024 * 1024;
        cfg.workers = 2;
        cfg.allowed_prefixes = vec![PathBuf::from("/dev")];
        cfg.require_char_devices = true;
        let server = BrokerServer::bind(cfg).expect("bind real BrokerServer");
        let shutdown = server.shutdown_handle();
        let thread = thread::spawn(move || {
            let _ = server.run();
        });
        (sock, shutdown, thread)
    };

    let build_sandbox = |sock: &PathBuf, uuid_str: &str, extra: &str| {
        let mut spec = format!(
            "minor={minor},id={rm_gpu_id:#x},uuid={uuid_str},pci={}",
            gpu.bus_location
        );
        if !extra.is_empty() {
            spec.push(',');
            spec.push_str(extra);
        }
        let mut flags = GpuFlags::default();
        flags
            .set("--gpu-broker", sock.to_str().unwrap().into())
            .unwrap();
        flags
            .set("--nvidia-driver", inv.driver_version.clone())
            .unwrap();
        flags.set("--nvidia-dev-dir", "/dev".into()).unwrap();
        flags.set("--nvidia-gpu", spec).unwrap();
        flags.resolve().unwrap().unwrap()
    };

    // 1. Pass path: real card, real UUID, real char devices.
    let tmp = TempDir::new("rvisor-live-card-id");
    let (sock_ok, shutdown_ok, thread_ok) = start_real_broker(&tmp, "ok.sock");
    let tvfs_ok = TestVfs::new();
    let installed = build_sandbox(&sock_ok, &real_uuid.to_string(), "")
        .install_mappable(
            &tvfs_ok.vfs,
            &tvfs_ok.thread,
            &tvfs_ok.devfs,
            Arc::new(MockDeviceRegistry::new()),
        )
        .expect("live NVIDIA install with matching UUID must succeed");
    assert!(tvfs_ok.stat_dev(b"/dev/nvidia0").is_ok());
    let observer = BrokerClient::attach_standby(&sock_ok).unwrap();
    assert_eq!(observer.get_state().unwrap().fds.len(), 1);
    drop(observer);
    drop(installed);
    drop(tvfs_ok);
    shutdown_ok.shutdown();
    thread_ok.join().unwrap();

    // 2. Refusal path: deliberately flipped UUID against the real driver.
    let mut wrong_bytes = real_uuid.0;
    wrong_bytes[0] ^= 0xFF;
    let wrong_uuid = rvisor_warden_gpu::nvidia::GpuUuid::from_bytes(wrong_bytes);
    let (sock_bad, shutdown_bad, thread_bad) = start_real_broker(&tmp, "bad-uuid.sock");
    let tvfs_bad = TestVfs::new();
    let err = build_sandbox(&sock_bad, &wrong_uuid.to_string(), "")
        .install(&tvfs_bad.vfs, &tvfs_bad.thread, &tvfs_bad.devfs)
        .expect_err("mismatched UUID on live NVIDIA card must fail");
    assert!(
        err.contains(&format!("minor {minor}"))
            && err.contains(&wrong_uuid.to_string())
            && err.contains("driver UUID"),
        "unexpected live mismatch error: {err}"
    );
    assert!(tvfs_bad.stat_dev(b"/dev/nvidiactl").is_err());
    assert!(tvfs_bad.stat_dev(b"/dev/nvidia0").is_err());
    shutdown_bad.shutdown();
    thread_bad.join().unwrap();
}
