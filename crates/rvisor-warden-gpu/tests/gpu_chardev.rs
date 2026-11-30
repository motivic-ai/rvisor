#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Guest character-device seam end to end: a real static musl x86-64 guest on
//! `PtracePlatform` opens `/dev/nvidiactl`, `/dev/nvidia0`, `/dev/nvidia-uvm`, and
//! `/dev/dxg`, and its `open`/`ioctl`/`poll`/`close` reach `NvidiaProxy` (mock driver
//! behind `MockNvidiaBroker`; no NVIDIA driver on this host) and `DxgProxy` over a real
//! `rvisor-warden-gpuio` broker child (live `/dev/dxg`; skipped with a `SKIP` line on
//! stdout when absent, a failure under `RVISOR_REQUIRE_DXG=1`).
//!
//! Blocking `poll`/`epoll_wait` on NVIDIA files wake on host events raised by the mock
//! driver and, end to end, by a real broker child watching socket-pair "devices".

#[path = "support/sandbox.rs"]
mod sandbox;
#[path = "support/socket_nvidia.rs"]
mod socket_nvidia;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    EPOLL_CTL_ADD, EPOLLIN, EpollEvent, FdTable, Filesystem, MemFs, MountFlags, OpenFlags,
    PollEvents, Vfs, major, minor,
};
use rvisor_kernel_sys::TaskExit;
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::chardev::PollWaker;
use rvisor_warden_gpu::chardev::{
    NVIDIA_CTL_MINOR, NVIDIA_MAJOR, install_dxg_device, install_nvidia_devices,
};
use rvisor_warden_gpu::dxg::{DXG_DEVICE_PATH, DxgProxy};
use rvisor_warden_gpu::nvidia::{GpuUuid, HostGpuConfig, MockNvidiaBroker, NvidiaProxy};
use rvisor_warden_gpu::passthrough::{
    BrokerFdId, BrokerTransport, CapabilityMask, VirtualDeviceKind,
};

use sandbox::{
    BrokerChild, GuestRun, PASS_MARKER, SideView, TempDir, broker_args, compile_guest, run_guest,
};
use socket_nvidia::SocketNvidiaTransport;

// Must match `support/gpu_guest.rs`.
const HOST_GPU_IDS: [u32; 2] = [0x0000_0A00, 0x0000_0B00];
const ASSIGNED_PCI_DEVICE_ID: u16 = 0x2B85;
const TOCTOU_ADDR: u64 = 0x2000_0000;
const VIRTUAL_GPU_ID: u32 = 0x0001_0000;
const NV_ESC_ATTACH_GPUS_TO_FD_NR: u64 = 0xD4;

const ARENA_BASE: u64 = 0x0000_3A00_0000_0000;
/// Per-test arena bases for the socket-device broker tests (disjoint from `ARENA_BASE`).
const POLL_ARENA_BASE: u64 = 0x0000_3A40_0000_0000;
const DEATH_ARENA_BASE: u64 = 0x0000_3A80_0000_0000;
const ARENA_SIZE: usize = 4 * 1024 * 1024;
const GUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// A missed wakeup leaves the guest in `poll(-1)` until this watchdog kills it.
const POLL_TIMEOUT: Duration = Duration::from_secs(20);

fn host_gpu(host_gpu_id: u32, host_minor: u32, pci_device_id: u16) -> HostGpuConfig {
    HostGpuConfig {
        host_minor,
        host_gpu_id,
        pci_domain: 0,
        pci_bus: 0x41 + host_minor as u8,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id,
        model_name: "mock".into(),
        driver_version: "580.196.11".into(),
        uuid: GpuUuid::from_bytes([host_minor as u8; 16]),
        total_vram_bytes: 32 << 30,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    }
}

fn host_gpus() -> Vec<HostGpuConfig> {
    vec![
        host_gpu(HOST_GPU_IDS[0], 3, 0x1111),
        host_gpu(HOST_GPU_IDS[1], 7, ASSIGNED_PCI_DEVICE_ID),
    ]
}

/// Two host GPUs; only the second is assigned to the sandbox.
fn mock_nvidia_proxy() -> Arc<NvidiaProxy<MockNvidiaBroker>> {
    nvidia_proxy(MockNvidiaBroker::new(host_gpus()))
}

fn nvidia_proxy<B: BrokerTransport>(broker: B) -> Arc<NvidiaProxy<B>> {
    Arc::new(NvidiaProxy::new(
        broker,
        vec![host_gpus()[1].clone()],
        CapabilityMask::DEFAULT_COMPUTE,
    ))
}

fn ctl_broker_fd<B: BrokerTransport>(proxy: &NvidiaProxy<B>) -> BrokerFdId {
    proxy
        .passthrough()
        .open_fds()
        .into_iter()
        .find(|f| f.virtual_minor == NVIDIA_CTL_MINOR)
        .expect("guest opened /dev/nvidiactl")
        .broker_fd
}

fn gpu0_broker_fd<B: BrokerTransport>(proxy: &NvidiaProxy<B>) -> BrokerFdId {
    proxy
        .passthrough()
        .open_fds()
        .into_iter()
        .find(|f| matches!(f.device_kind, VirtualDeviceKind::NvidiaGpu { .. }))
        .expect("guest opened /dev/nvidia0")
        .broker_fd
}

/// Waits for the proxy's `gpu-poll-wake` thread to exit after its last owner is gone.
fn assert_poll_waker_exits(waker: PollWaker) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !waker.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "gpu-poll-wake thread outlived its proxy"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Re-exec target running the real broker CLI in its own process (distinct TGID).
#[test]
fn subproc_gpuio_broker_helper() {
    let Ok(args) = std::env::var("RVISOR_GPU_CHARDEV_BROKER_ARGS") else {
        return;
    };
    std::process::exit(rvisor_warden_gpuio::run_broker_cli(args.split('\x1f')));
}

fn spawn_broker(dir: &TempDir, arena_base: u64) -> BrokerChild {
    let socket = dir.0.join("gpuio.sock");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "subproc_gpuio_broker_helper",
        "--nocapture",
        "--quiet",
    ])
    .env(
        "RVISOR_GPU_CHARDEV_BROKER_ARGS",
        broker_args(&socket, arena_base, ARENA_SIZE).join("\x1f"),
    );
    BrokerChild::spawn(cmd, socket)
}

struct HostVfs {
    vfs: Arc<Vfs>,
    thread: RegisteredThread,
    fs_ctx: Handle<rvisor_kernel_core::kind::FsContext>,
    fds: Arc<FdTable>,
    dev: Arc<Filesystem>,
    _root: MemFs,
}

fn host_vfs() -> HostVfs {
    sandbox::init_linux_host();
    let quiescence = QuiescenceDomain::new();
    let vfs = Vfs::new(Arc::clone(&quiescence)).unwrap();
    let thread = quiescence.register();
    let root = MemFs::new(quiescence, &thread, Arc::clone(vfs.mem_store())).unwrap();
    vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/dev", 0o755).unwrap();
    let (devfs, _devpts) = vfs.mount_devfs(&thread, fs_ctx, b"/dev").unwrap();
    HostVfs {
        vfs,
        thread,
        fs_ctx,
        fds: FdTable::with_default_limit(),
        dev: devfs.filesystem(),
        _root: root,
    }
}

#[test]
fn nvidia_device_files_virtual_numbers_poll_latch_path_and_release() {
    let env = host_vfs();
    let proxy = mock_nvidia_proxy();
    install_nvidia_devices(&env.vfs, &env.thread, &env.dev, Arc::clone(&proxy)).unwrap();
    let open = |path: &[u8], flags| {
        env.vfs
            .open(&env.thread, env.fs_ctx, &env.fds, path, flags, 0)
    };

    let ctl = open(b"/dev/nvidiactl", OpenFlags::RDWR).unwrap();
    let st = env.vfs.fstat(&env.thread, &env.fds, ctl).unwrap();
    assert_eq!(
        (major(st.rdev), minor(st.rdev)),
        (NVIDIA_MAJOR, NVIDIA_CTL_MINOR)
    );
    let gpu0 = open(b"/dev/nvidia0", OpenFlags::RDWR).unwrap();
    let st = env.vfs.fstat(&env.thread, &env.fds, gpu0).unwrap();
    assert_eq!((major(st.rdev), minor(st.rdev)), (NVIDIA_MAJOR, 0));
    assert!(open(b"/dev/nvidia1", OpenFlags::RDWR).is_err());
    let broker = proxy.passthrough().broker();
    assert_eq!(broker.open_fd_count(), 2);

    // Poll readiness comes from the broker's latched host events, then clears.
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, ctl).unwrap(),
        PollEvents::EMPTY
    );
    broker.inject_poll_event(ctl_broker_fd(&proxy), PollEvents::PRI.0);
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, ctl).unwrap(),
        PollEvents::PRI
    );
    assert_eq!(
        env.vfs.poll_readiness(&env.thread, &env.fds, ctl).unwrap(),
        PollEvents::EMPTY
    );

    // O_PATH opens never reach the broker; closing one never closes a broker descriptor.
    let path_fd = open(b"/dev/nvidiactl", OpenFlags::PATH).unwrap();
    assert_eq!(broker.open_fd_count(), 2);
    env.vfs.close(&env.thread, &env.fds, path_fd).unwrap();
    assert_eq!(broker.open_fd_count(), 2);

    // A dup shares the open file description; the broker fd goes with the last close.
    let dup = env.vfs.dup(&env.thread, &env.fds, gpu0).unwrap();
    env.vfs.close(&env.thread, &env.fds, gpu0).unwrap();
    assert_eq!(broker.open_fd_count(), 2);
    env.vfs.close(&env.thread, &env.fds, dup).unwrap();
    env.vfs.close(&env.thread, &env.fds, ctl).unwrap();
    assert_eq!(broker.open_fd_count(), 0);
    assert!(proxy.passthrough().open_fds().is_empty());
}

#[test]
fn nvidia_epoll_add_needs_broker_poll_notifications_and_never_works_on_uvm() {
    let check = |proxy, path: &[u8]| {
        let env = host_vfs();
        install_nvidia_devices(&env.vfs, &env.thread, &env.dev, proxy).unwrap();
        let fd = env
            .vfs
            .open(&env.thread, env.fs_ctx, &env.fds, path, OpenFlags::RDWR, 0)
            .unwrap();
        let epfd = env.vfs.epoll_create1(&env.thread, &env.fds, 0).unwrap();
        let ev = EpollEvent {
            events: EPOLLIN,
            data: 0,
        };
        let ready = env.vfs.poll_readiness(&env.thread, &env.fds, fd).unwrap();
        let added = env
            .vfs
            .epoll_ctl(&env.thread, &env.fds, epfd, EPOLL_CTL_ADD, fd, Some(ev));
        (ready, added)
    };
    assert_eq!(
        check(mock_nvidia_proxy(), b"/dev/nvidiactl"),
        (PollEvents::EMPTY, Ok(()))
    );
    // `uvm_fops` has no `.poll`: always ready (`DEFAULT_POLLMASK`), never in an epoll set.
    assert_eq!(
        check(mock_nvidia_proxy(), b"/dev/nvidia-uvm"),
        (PollEvents(0x0145), Err(Errno::EPERM))
    );
    // An `N - 1` broker sends no notifications: Linux-incompatible, but nothing could wake it.
    let n_minus_1 = MockNvidiaBroker::new(host_gpus()).without_poll_notifier();
    assert_eq!(
        check(nvidia_proxy(n_minus_1), b"/dev/nvidiactl"),
        (PollEvents::EMPTY, Err(Errno::EPERM))
    );
}

#[test]
fn second_install_on_one_proxy_is_refused() {
    let env = host_vfs();
    let proxy = mock_nvidia_proxy();
    install_nvidia_devices(&env.vfs, &env.thread, &env.dev, Arc::clone(&proxy)).unwrap();
    let again = host_vfs();
    assert!(install_nvidia_devices(&again.vfs, &again.thread, &again.dev, proxy).is_err());
}

/// Host side of the guest's `pollwait` steps: one `POLLIN` on `nvidiactl` per marker,
/// and on `nvidia0` as well for `EPOLL BOTH`.
fn raise_pollwait_events<B: BrokerTransport>(
    view: SideView<'_>,
    proxy: &NvidiaProxy<B>,
    raise: impl Fn(BrokerFdId),
) {
    for (marker, delay_ms) in [
        ("POLL BLOCK", 200),
        ("POLL EARLY", 0),
        ("EPOLL BLOCK", 200),
        ("EPOLL EARLY", 0),
        ("EPOLL BOTH", 0),
    ] {
        if !view.wait_stdout(marker, 1) {
            return;
        }
        std::thread::sleep(Duration::from_millis(delay_ms));
        raise(ctl_broker_fd(proxy));
        if marker == "EPOLL BOTH" {
            raise(gpu0_broker_fd(proxy));
        }
    }
}

#[test]
fn live_guest_blocking_poll_and_epoll_wake_on_mock_driver_events() {
    let elf = compile_guest();
    let proxy = mock_nvidia_proxy();
    let mut file = None;
    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"pollwait"],
        POLL_TIMEOUT,
        |vfs, thread, dev| {
            file = Some(install_nvidia_devices(vfs, thread, dev, Arc::clone(&proxy)).unwrap());
        },
        |view| {
            raise_pollwait_events(view, &proxy, |fd| {
                let broker = proxy.passthrough().broker();
                broker.inject_poll_event(fd, PollEvents::IN.0);
            });
        },
    );
    assert_guest_passed(&run);
    let file = file.unwrap();
    assert_eq!(file.poll_waiter_count(), 0, "exit leaked waiters");
    assert_eq!(proxy.passthrough().broker().open_fd_count(), 0);
    let waker = file.poll_waker().unwrap();
    drop((file, proxy));
    assert_poll_waker_exits(waker);
}

#[test]
fn live_guest_blocking_poll_and_epoll_wake_through_gpuio_broker() {
    let elf = compile_guest();
    let dir = TempDir::new("rvisor-gpu-poll");
    let mut broker = spawn_broker(&dir, POLL_ARENA_BASE);
    let proxy = nvidia_proxy(SocketNvidiaTransport::attach(&broker.socket_path));
    let mut file = None;
    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"pollwait"],
        POLL_TIMEOUT,
        |vfs, thread, dev| {
            file = Some(install_nvidia_devices(vfs, thread, dev, Arc::clone(&proxy)).unwrap());
        },
        |view| {
            raise_pollwait_events(view, &proxy, |fd| proxy.passthrough().broker().raise(fd));
        },
    );
    assert_guest_passed(&run);
    let file = file.unwrap();
    assert_eq!(file.poll_waiter_count(), 0);
    assert!(proxy.passthrough().open_fds().is_empty());
    let waker = file.poll_waker().unwrap();
    drop((file, proxy));
    assert_poll_waker_exits(waker);
    assert!(
        broker.wait_exit().success(),
        "last close must end the broker"
    );
}

#[test]
fn live_guest_blocked_poll_reports_pollerr_when_broker_dies() {
    let elf = compile_guest();
    let dir = TempDir::new("rvisor-gpu-poll-death");
    let mut broker = spawn_broker(&dir, DEATH_ARENA_BASE);
    let proxy = nvidia_proxy(SocketNvidiaTransport::attach(&broker.socket_path));
    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"brokerdeath"],
        POLL_TIMEOUT,
        |vfs, thread, dev| {
            install_nvidia_devices(vfs, thread, dev, Arc::clone(&proxy)).unwrap();
        },
        |view| {
            if view.wait_stdout("DEATH BLOCK", 1) {
                std::thread::sleep(Duration::from_millis(200));
                broker.kill();
            }
        },
    );
    assert_guest_passed(&run);
}

/// Stands in for a second guest thread (no `clone` yet): once the guest has faulted in
/// the ID page, keep flipping it between valid and unassigned GPU IDs.
fn flip_attach_ids(view: SideView<'_>) {
    let ids = |v: u32| [v.to_le_bytes(); 4].concat();
    let (valid, forged) = (ids(VIRTUAL_GPU_ID), ids(HOST_GPU_IDS[0]));
    while !view.stdout_contains("IDS READY") {
        if view.stop.load(Ordering::Acquire) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    while !view.stop.load(Ordering::Acquire) {
        let _ = view.mm.copy_out(view.space, TOCTOU_ADDR, &valid);
        let _ = view.mm.copy_out(view.space, TOCTOU_ADDR, &forged);
    }
}

fn assert_guest_passed(run: &GuestRun) {
    eprintln!("guest stdout:\n{}", run.stdout);
    assert!(!run.timed_out, "guest timed out; stdout: {}", run.stdout);
    assert_eq!(
        run.exit,
        TaskExit::GroupExited(0),
        "nonzero exit pinpoints the failing guest step; stdout: {}",
        run.stdout
    );
    assert!(run.stdout.contains(PASS_MARKER), "stdout: {}", run.stdout);
}

#[test]
fn live_guest_nvidia_mock_through_chardev_seam() {
    let elf = compile_guest();
    let nvidia = mock_nvidia_proxy();

    // The mock driver records whether it ever saw an untranslated or unassigned GPU ID.
    let attach_calls = Arc::new(AtomicU64::new(0));
    let calls = Arc::clone(&attach_calls);
    nvidia
        .passthrough()
        .broker()
        .set_audit_hook(Arc::new(move |request, bytes| {
            if request & 0xFF != NV_ESC_ATTACH_GPUS_TO_FD_NR {
                return true;
            }
            calls.fetch_add(1, Ordering::Relaxed);
            // 0 and NV0000_CTRL_GPU_INVALID_ID pass through untranslated by design.
            bytes.as_chunks::<4>().0.iter().all(|w| {
                let id = u32::from_le_bytes(*w);
                id == HOST_GPU_IDS[1] || id == 0 || id == u32::MAX
            })
        }));

    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"nvidia"],
        GUEST_TIMEOUT,
        |vfs, thread, dev| {
            install_nvidia_devices(vfs, thread, dev, Arc::clone(&nvidia)).unwrap();
        },
        flip_attach_ids,
    );
    assert_guest_passed(&run);

    let toctou = run
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix("TOCTOU "))
        .expect("TOCTOU line");
    let count = |key: &str| -> u64 {
        toctou
            .split_whitespace()
            .find_map(|kv| kv.strip_prefix(key))
            .and_then(|v| v.parse().ok())
            .unwrap()
    };
    let (accepted, rejected) = (count("accepted="), count("rejected="));
    assert!(
        accepted > 0 && rejected > 0,
        "host mutator never raced the guest: {toctou}"
    );
    let broker = nvidia.passthrough().broker();
    assert_eq!(broker.audit_violations(), 0);
    assert_eq!(attach_calls.load(Ordering::Relaxed), accepted);
    assert_eq!(broker.open_fd_count(), 0, "guest close leaked broker fds");
}

/// Skips (visibly, on stdout) without `/dev/dxg`; `RVISOR_REQUIRE_DXG=1` turns the skip into a failure.
#[test]
fn live_guest_dxg_through_chardev_seam() {
    if !Path::new(DXG_DEVICE_PATH).exists() {
        assert!(
            std::env::var_os("RVISOR_REQUIRE_DXG").is_none_or(|v| v != "1"),
            "RVISOR_REQUIRE_DXG=1 but {DXG_DEVICE_PATH} is absent"
        );
        println!("SKIP live_guest_dxg_through_chardev_seam: {DXG_DEVICE_PATH} absent");
        return;
    }
    let elf = compile_guest();
    let dir = TempDir::new("rvisor-gpu-chardev");
    let mut broker = spawn_broker(&dir, ARENA_BASE);
    let transport = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
    let (luid, _) = sandbox::pick_dxg_luid(&transport);
    let proxy = Arc::new(DxgProxy::new(transport, vec![luid]));

    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"dxg"],
        GUEST_TIMEOUT,
        |vfs, thread, dev| install_dxg_device(vfs, thread, dev, Arc::clone(&proxy)).unwrap(),
        |_| {},
    );
    assert_guest_passed(&run);

    let want = format!("DXG luid={:08x}:{:08x}", luid.b, luid.a);
    assert!(run.stdout.contains(&want), "stdout: {}", run.stdout);
    assert_eq!(
        proxy.broker_fd(),
        None,
        "last guest close must close /dev/dxg"
    );
    let proxy = Arc::into_inner(proxy).expect("sole DxgProxy owner");
    proxy.into_broker().detach().unwrap();
    assert!(broker.wait_exit().success());
}

/// Descriptors embedded in ioctl structs (`ctl_fd`, `rmCtrlFd`, event, mapping and `uvmFd`)
/// resolve through the caller's descriptor table, on an ABI-wired proxy over a driver
/// stand-in that speaks the driver's own layouts.
mod embedded_fds {
    use std::mem::offset_of;
    use std::sync::Mutex;

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_core::{ExtentRun, Prot};
    use rvisor_kernel_fs::GuestMemoryIo;
    use rvisor_warden_gpu::abi::constants as c;
    use rvisor_warden_gpu::abi::structs::{
        NvIoctlAllocOsEvent, NvIoctlCardInfo, NvIoctlNvos33ParametersWithFd, NvPciInfo,
        Nvos33Parameters, UvmMmInitializeParams, UvmRegisterGpuParams,
    };
    use rvisor_warden_gpu::nvidia::MigSliceAssignment;
    use rvisor_warden_gpu::passthrough::{
        BrokerFdId, BrokerTransport, PassthroughError, TransientMapId, TransientMapping,
    };

    use super::*;

    // Must match `support/gpu_guest.rs`.
    const HOST_UUID: [u8; 16] = [0xAA; 16];
    const VISIBLE_UUID: [u8; 16] = [0xBB; 16];
    const DRIVER_STATUS: u32 = 0x77;

    const DRIVER_VERSION: &str = "580.196.11";
    const HOST_MINORS: [u32; 2] = [3, 7];
    const ASSIGNED_HOST_NODE: &str = "/dev/nvidia7";
    /// Far from guest descriptor numbers and from the proxy's side-table ids.
    const BROKER_FD_BASE: u32 = 0x5A5A_0000;
    const CARD_TABLE: usize = 32 * NvIoctlCardInfo::SIZE;
    const MEM_BASE: u64 = 0x1000;

    fn nv_iowr(nr: u32, size: usize) -> u64 {
        (3 << 30) | ((size as u64) << 16) | (u64::from(c::NV_IOCTL_MAGIC) << 8) | u64::from(nr)
    }

    fn host_card(index: usize) -> NvIoctlCardInfo {
        let minor = HOST_MINORS[index];
        NvIoctlCardInfo {
            valid: 1,
            pci_info: NvPciInfo {
                domain: 0,
                bus: 0x41 + minor as u8,
                slot: 0,
                function: 0,
                vendor_id: 0x10DE,
                device_id: [0x1111, ASSIGNED_PCI_DEVICE_ID][index],
            },
            gpu_id: HOST_GPU_IDS[index],
            interrupt_line: 0x10,
            reg_address: 0xF000_0000 + (u64::from(minor) << 24),
            reg_size: 16 << 20,
            fb_address: 0xE000_0000,
            fb_size: 256 << 20,
            minor_number: minor,
            dev_name: *b"host-gpu-n",
        }
    }

    type MidCall = Box<dyn FnOnce(&RealLayoutDriver) + Send>;

    /// Driver stand-in in the layouts of [`DRIVER_VERSION`]: records every open, close
    /// and parameter block it is handed.
    #[derive(Default)]
    struct RealLayoutDriver {
        opened: Mutex<Vec<String>>,
        closed: Mutex<Vec<u32>>,
        seen: Mutex<Vec<(u32, u64, Vec<u8>)>>,
        /// Runs once inside the next ioctl, as a second guest thread would.
        mid_call: Mutex<Option<MidCall>>,
    }

    impl RealLayoutDriver {
        /// Broker descriptor of the `nth` open of `path`.
        fn fd_of(&self, path: &str, nth: usize) -> u32 {
            let opened = self.opened.lock().unwrap();
            let mut hits = (0..).zip(opened.iter()).filter(|(_, p)| *p == path);
            BROKER_FD_BASE + hits.nth(nth).expect("device was opened").0
        }

        fn is_open(&self, fd: u32) -> bool {
            !self.closed.lock().unwrap().contains(&fd)
        }

        fn open_count(&self) -> usize {
            self.opened.lock().unwrap().len() - self.closed.lock().unwrap().len()
        }

        /// `(descriptor, parameter block)` of every `request` the driver was handed.
        fn seen(&self, request: u64) -> Vec<(u32, Vec<u8>)> {
            let seen = self.seen.lock().unwrap();
            let hits = seen.iter().filter(|(_, r, _)| *r == request);
            hits.map(|(fd, _, block)| (*fd, block.clone())).collect()
        }
    }

    fn unused<T>() -> Result<T, PassthroughError> {
        Err(PassthroughError::InvalidArgument("unused".into()))
    }

    impl BrokerTransport for RealLayoutDriver {
        fn open_device(&self, path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
            let mut opened = self.opened.lock().unwrap();
            opened.push(path.into());
            Ok(BrokerFdId(BROKER_FD_BASE + opened.len() as u32 - 1))
        }

        fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
            self.closed.lock().unwrap().push(fd.0);
            Ok(())
        }

        fn ioctl(
            &self,
            fd: BrokerFdId,
            request: u64,
            _arena_offset: u64,
            block: &mut [u8],
        ) -> Result<i32, PassthroughError> {
            self.seen
                .lock()
                .unwrap()
                .push((fd.0, request, block.to_vec()));
            let mid_call = self.mid_call.lock().unwrap().take();
            if let Some(mid_call) = mid_call {
                mid_call(self);
            }
            let status = |block: &mut [u8], off: usize| {
                block[off..off + 4].copy_from_slice(&DRIVER_STATUS.to_le_bytes());
            };
            if request == nv_iowr(c::NV_ESC_CARD_INFO, CARD_TABLE) {
                block.fill(0);
                for index in 0..HOST_MINORS.len() {
                    let entry = &mut block[index * NvIoctlCardInfo::SIZE..];
                    host_card(index).write_bytes(entry).unwrap();
                }
            } else if request == nv_iowr(c::NV_ESC_ALLOC_OS_EVENT, NvIoctlAllocOsEvent::SIZE) {
                status(block, offset_of!(NvIoctlAllocOsEvent, status));
            } else if request
                == nv_iowr(c::NV_ESC_RM_MAP_MEMORY, NvIoctlNvos33ParametersWithFd::SIZE)
            {
                let params = offset_of!(NvIoctlNvos33ParametersWithFd, params);
                status(block, params + offset_of!(Nvos33Parameters, status));
            }
            Ok(0)
        }

        fn import_fd(&self, _: u32) -> Result<BrokerFdId, PassthroughError> {
            unused()
        }

        fn export_fd(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
            unused()
        }

        fn map_transient(
            &self,
            _: ExtentRun,
            _: Prot,
        ) -> Result<TransientMapping, PassthroughError> {
            unused()
        }

        fn unmap_transient(&self, _: TransientMapId) -> Result<(), PassthroughError> {
            Ok(())
        }

        fn arm_poll(&self, _: BrokerFdId, _: u32) -> Result<(), PassthroughError> {
            Ok(())
        }

        fn take_poll_latch(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
            Ok(0)
        }

        fn arena_base(&self) -> u64 {
            0x0000_7F00_0000_0000
        }

        fn arena_capacity(&self) -> usize {
            ARENA_SIZE
        }
    }

    /// The second host GPU, as a MIG slice so its guest-visible UUID is not the host's.
    fn abi_proxy() -> Arc<NvidiaProxy<RealLayoutDriver>> {
        let card = host_card(1);
        let gpu = HostGpuConfig {
            host_minor: card.minor_number,
            host_gpu_id: card.gpu_id,
            pci_domain: card.pci_info.domain,
            pci_bus: card.pci_info.bus,
            pci_slot: card.pci_info.slot,
            pci_function: card.pci_info.function,
            pci_vendor_id: card.pci_info.vendor_id,
            pci_device_id: card.pci_info.device_id,
            model_name: "mock".into(),
            driver_version: DRIVER_VERSION.into(),
            uuid: GpuUuid::from_bytes(HOST_UUID),
            total_vram_bytes: 32 << 30,
            mig_slice: Some(MigSliceAssignment {
                gi_id: 1,
                ci_id: 0,
                gi_cap_minor: 20,
                ci_cap_minor: 21,
                slice_profile: "1g.10gb".into(),
                mig_uuid: GpuUuid::from_bytes(VISIBLE_UUID),
                memory_bytes: 8 << 30,
            }),
            guest_uuid: None,
            guest_pci: None,
        };
        let proxy = NvidiaProxy::with_driver_version_str(
            RealLayoutDriver::default(),
            vec![gpu],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        );
        Arc::new(proxy.unwrap())
    }

    /// Flat memory at [`MEM_BASE`] for ioctls issued from the host side.
    struct HostMemory(Mutex<Vec<u8>>);

    impl GuestMemoryIo for HostMemory {
        fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
            let off = (addr - MEM_BASE) as usize;
            let bytes = self.0.lock().unwrap();
            dst.copy_from_slice(bytes.get(off..off + dst.len()).ok_or(Errno::EFAULT)?);
            Ok(())
        }

        fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno> {
            let off = (addr - MEM_BASE) as usize;
            let mut bytes = self.0.lock().unwrap();
            let dst = bytes.get_mut(off..off + src.len()).ok_or(Errno::EFAULT)?;
            dst.copy_from_slice(src);
            Ok(())
        }
    }

    #[test]
    fn embedded_descriptor_closed_and_reused_mid_call_stays_the_file_that_was_resolved() {
        let mut env = host_vfs();
        let proxy = abi_proxy();
        install_nvidia_devices(&env.vfs, &env.thread, &env.dev, Arc::clone(&proxy)).unwrap();
        let open = |path: &[u8]| {
            env.vfs
                .open(&env.thread, env.fs_ctx, &env.fds, path, OpenFlags::RDWR, 0)
                .unwrap()
        };
        let ctl = open(b"/dev/nvidiactl");
        let gpu = open(b"/dev/nvidia0");
        let driver = proxy.passthrough().broker();
        let ctl_broker = driver.fd_of("/dev/nvidiactl", 0);
        let request = nv_iowr(c::NV_ESC_REGISTER_FD, 4);
        let mem = HostMemory(Mutex::new(ctl.to_le_bytes().to_vec()));
        let (vfs, fds, fs_ctx) = (Arc::clone(&env.vfs), Arc::clone(&env.fds), env.fs_ctx);
        let domain = Arc::clone(env.thread.domain());
        let mut register = || {
            env.vfs
                .ioctl_with_memory(&mut env.thread, &env.fds, gpu, request, MEM_BASE, &mem)
        };

        // A second guest thread at the worst moment: while the driver runs the ioctl it
        // closes `ctl` and gets the number back as a UVM file.
        *driver.mid_call.lock().unwrap() = Some(Box::new(move |driver| {
            let racer = std::thread::spawn(move || {
                let thread = domain.register();
                vfs.close(&thread, &fds, ctl).unwrap();
                let path = b"/dev/nvidia-uvm";
                vfs.open(&thread, fs_ctx, &fds, path, OpenFlags::RDWR, 0)
            });
            assert_eq!(racer.join().unwrap(), Ok(ctl));
            assert!(driver.is_open(ctl_broker), "released under a running ioctl");
        }));
        assert_eq!(register(), Ok(0));

        let gpu_broker = driver.fd_of(ASSIGNED_HOST_NODE, 0);
        let handed = vec![(gpu_broker, ctl_broker.to_le_bytes().to_vec())];
        assert_eq!(driver.seen(request), handed);
        // The pin went with the ioctl: only now is the closed control file released.
        assert!(!driver.is_open(ctl_broker));
        assert_eq!(driver.open_count(), 2);

        // The number names a UVM file now, which is no `ctl_fd`.
        assert_eq!(register(), Err(Errno::EINVAL));
        assert_eq!(driver.seen(request), handed);
        for fd in [ctl, gpu] {
            env.vfs.close(&env.thread, &env.fds, fd).unwrap();
        }
        assert_eq!(driver.open_count(), 0);
    }

    #[test]
    fn live_guest_embedded_fds_resolve_through_descriptor_table() {
        let elf = compile_guest();
        let proxy = abi_proxy();
        let run = run_guest(
            &elf,
            &[b"/bin/gpu_guest", b"fds"],
            GUEST_TIMEOUT,
            |vfs, thread, dev| {
                install_nvidia_devices(vfs, thread, dev, Arc::clone(&proxy)).unwrap();
            },
            |_| {},
        );
        assert_guest_passed(&run);

        // The guest's opens, in its order; its `O_PATH` open never reached the broker.
        let driver = proxy.passthrough().broker();
        let [ctl_a, ctl] = [0, 1].map(|nth| driver.fd_of("/dev/nvidiactl", nth));
        let gpu = driver.fd_of(ASSIGNED_HOST_NODE, 0);
        let [uvm, uvm_mm] = [0, 1].map(|nth| driver.fd_of("/dev/nvidia-uvm", nth));
        assert_eq!(driver.opened.lock().unwrap().len(), 5);

        // The driver got each accepted call once, naming broker descriptors, and none of
        // the refused ones.
        let handed = |request: u64, fd_offset: usize| {
            let mut seen = driver.seen(request);
            assert_eq!(seen.len(), 1, "request {request:#x}");
            let (on, block) = seen.pop().unwrap();
            let fd = u32::from_le_bytes(block[fd_offset..fd_offset + 4].try_into().unwrap());
            (on, fd, block)
        };
        let (on, fd, _) = handed(nv_iowr(c::NV_ESC_REGISTER_FD, 4), 0);
        assert_eq!((on, fd), (gpu, ctl));
        let (on, fd, _) = handed(
            nv_iowr(c::NV_ESC_ALLOC_OS_EVENT, NvIoctlAllocOsEvent::SIZE),
            offset_of!(NvIoctlAllocOsEvent, fd),
        );
        assert_eq!((on, fd), (ctl_a, ctl));
        let (on, fd, _) = handed(
            nv_iowr(c::NV_ESC_RM_MAP_MEMORY, NvIoctlNvos33ParametersWithFd::SIZE),
            offset_of!(NvIoctlNvos33ParametersWithFd, fd),
        );
        assert_eq!((on, fd), (ctl_a, gpu));
        let (on, fd, _) = handed(
            u64::from(c::UVM_MM_INITIALIZE),
            offset_of!(UvmMmInitializeParams, uvm_fd),
        );
        assert_eq!((on, fd), (uvm_mm, uvm));
        let (on, fd, block) = handed(
            u64::from(c::UVM_REGISTER_GPU),
            offset_of!(UvmRegisterGpuParams, rm_ctrl_fd),
        );
        assert_eq!((on, fd, &block[..16]), (uvm, ctl, &HOST_UUID[..]));
        let (on, host_gpu_id, _) = handed(nv_iowr(c::NV_ESC_ATTACH_GPUS_TO_FD, 4), 0);
        assert_eq!((on, host_gpu_id), (ctl_a, HOST_GPU_IDS[1]));

        // Nothing host-side in what the guest was handed back.
        let outs: Vec<(&str, Vec<u8>)> = run
            .stdout
            .lines()
            .filter_map(|line| line.strip_prefix("OUT ")?.split_once(' '))
            .map(|(name, hex)| {
                let byte = |i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
                (name, (0..hex.len()).step_by(2).map(byte).collect())
            })
            .collect();
        assert_eq!(outs.len(), 5, "stdout: {}", run.stdout);
        for (name, out) in &outs {
            let host_word = out.windows(4).any(|w| {
                let word = u32::from_le_bytes(w.try_into().unwrap());
                (BROKER_FD_BASE..BROKER_FD_BASE + 5).contains(&word) || HOST_GPU_IDS.contains(&word)
            });
            assert!(
                !host_word,
                "{name} carries a broker descriptor or host GPU id"
            );
            assert!(!out.windows(16).any(|w| w == HOST_UUID), "{name}");
        }
        let card = NvIoctlCardInfo {
            gpu_id: VIRTUAL_GPU_ID,
            minor_number: 0,
            interrupt_line: 0,
            dev_name: [0; 10],
            ..host_card(1)
        };
        assert_eq!(outs[0], ("card_info", card.to_bytes()));
        assert_eq!(driver.open_count(), 0, "guest close leaked broker fds");
    }
}
