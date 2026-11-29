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
