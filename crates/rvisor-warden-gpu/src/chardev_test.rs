use std::sync::atomic::AtomicU32;
use std::sync::{OnceLock, mpsc};
use std::time::Instant;

use rvisor_kernel_abi::mm::{PROT_READ, PROT_WRITE};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags};
use rvisor_kernel_table::{Handle, QuiescenceDomain};

use super::*;
use crate::abi::constants as c;
use crate::abi::structs::{NvIoctlNvos33ParametersWithFd, Nvos33Parameters};
use crate::nvidia::{IoctlCaller, MockNvidiaBroker};
use crate::object_tree::NonCheckpointableReason;
use crate::passthrough::{AtomicGuestMemory, CapabilityMask, VirtualDeviceKind, identity_fd_table};

struct NoopRegistry(AtomicU32);

impl DeviceRegistry for NoopRegistry {
    fn register(&self, _fd: OwnedFd) -> Result<u32, Errno> {
        Ok(self.0.fetch_add(1, Ordering::Relaxed))
    }
    fn unregister(&self, _device_id: u32) {}
}

struct BlockingRegistry {
    next: AtomicU32,
    gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl DeviceRegistry for BlockingRegistry {
    fn register(&self, _fd: OwnedFd) -> Result<u32, Errno> {
        let pair = self.gate.lock().unwrap().take();
        if let Some((entered, release)) = pair {
            let _ = entered.send(());
            release
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| Errno::ETIMEDOUT)?;
        }
        Ok(self.next.fetch_add(1, Ordering::Relaxed))
    }
    fn unregister(&self, _device_id: u32) {}
}

struct TestVfs {
    q: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    thread: RegisteredThread,
    fs_ctx: Handle<rvisor_kernel_core::kind::FsContext>,
    dev: Arc<Filesystem>,
    fds: Arc<FdTable>,
    _root: MemFs,
}

fn setup_vfs() -> TestVfs {
    static HOST: OnceLock<rvisor_kernel_platform::host::PortableHost> = OnceLock::new();
    let _ = rvisor_kernel_core::init_host(
        HOST.get_or_init(rvisor_kernel_platform::host::PortableHost::new),
    );
    let q = QuiescenceDomain::new();
    let vfs = Vfs::new(Arc::clone(&q)).unwrap();
    let thread = q.register();
    let root = MemFs::new(Arc::clone(&q), &thread, Arc::clone(vfs.mem_store())).unwrap();
    vfs.mount_root(&thread, root.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
    vfs.mkdir(&thread, fs_ctx, b"/dev", 0o755).unwrap();
    let (devfs, _) = vfs.mount_devfs(&thread, fs_ctx, b"/dev").unwrap();
    TestVfs {
        q,
        vfs,
        thread,
        fs_ctx,
        dev: devfs.filesystem(),
        fds: FdTable::with_default_limit(),
        _root: root,
    }
}

fn uvm_req(addr: u64, len: u64) -> MmapRequest {
    MmapRequest {
        addr,
        len,
        prot: PROT_READ | PROT_WRITE,
        flags: MAP_SHARED | MAP_FIXED,
        offset: addr,
        page_size: 4096,
    }
}

const fn nv_iowr(nr: u32, size: usize) -> u64 {
    (3u64 << 30) | ((size as u64) << 16) | ((b'F' as u64) << 8) | (nr as u64)
}

#[test]
fn uvm_mmap_tracks_through_device_file_and_ignores_frontend_nodes() {
    let env = setup_vfs();
    let proxy = Arc::new(
        NvidiaProxy::with_driver_version_str(
            MockNvidiaBroker::new(vec![]),
            vec![],
            CapabilityMask::DEFAULT_COMPUTE,
            "580.196.11",
            false,
        )
        .unwrap(),
    );
    install_nvidia_devices_mappable(
        &env.vfs,
        &env.thread,
        &env.dev,
        Arc::clone(&proxy),
        Arc::new(NoopRegistry(AtomicU32::new(1))),
    )
    .unwrap();

    let open = |p: &[u8]| {
        env.vfs
            .open(&env.thread, env.fs_ctx, &env.fds, p, OpenFlags::RDWR, 0)
            .unwrap()
    };
    let ctl_fd = open(b"/dev/nvidiactl");
    let uvm_fd1 = open(b"/dev/nvidia-uvm");
    let uvm_fd2 = open(b"/dev/nvidia-uvm");

    let open_fds = proxy.passthrough().open_fds();
    let ctl_gfd = open_fds
        .iter()
        .find(|f| f.device_kind == VirtualDeviceKind::NvidiaCtl)
        .unwrap()
        .guest_fd;
    let uvm_gfd1 = open_fds
        .iter()
        .find(|f| f.device_kind == VirtualDeviceKind::NvidiaUvm)
        .unwrap()
        .guest_fd;

    let mem = AtomicGuestMemory::new(0x10_0000, 0x1000);
    let p = NvIoctlNvos33ParametersWithFd {
        params: Nvos33Parameters {
            length: 4096,
            ..Default::default()
        },
        fd: ctl_gfd.0 as i32,
    };
    mem.write_bytes(0x10_0000, &p.to_bytes()).unwrap();
    let n = NvIoctlNvos33ParametersWithFd::SIZE;
    assert_eq!(
        proxy.ioctl_with_fds(
            IoctlCaller::Guest,
            ctl_gfd,
            nv_iowr(c::NV_ESC_RM_MAP_MEMORY, n),
            0x10_0000,
            n,
            &mem,
            &identity_fd_table,
        ),
        Ok(0)
    );

    let fe_req = MmapRequest {
        addr: 0x2000_0000,
        len: 4096,
        prot: PROT_READ | PROT_WRITE,
        flags: MAP_SHARED,
        offset: 0,
        page_size: 4096,
    };

    assert_eq!(
        env.vfs
            .mmap_device(
                &env.thread,
                &env.fds,
                uvm_fd1,
                &MmapRequest {
                    page_size: 0,
                    ..uvm_req(0x3000_0000, 4096)
                },
            )
            .unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        env.vfs
            .mmap_device(
                &env.thread,
                &env.fds,
                ctl_fd,
                &MmapRequest {
                    page_size: 0,
                    ..fe_req
                },
            )
            .unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        env.vfs
            .mmap_device(
                &env.thread,
                &env.fds,
                uvm_fd1,
                &uvm_req(0x3000_0000, u64::MAX),
            )
            .unwrap_err(),
        Errno::ENOMEM
    );

    let ctl_map = env
        .vfs
        .mmap_device(&env.thread, &env.fds, ctl_fd, &fe_req)
        .unwrap();
    assert!(proxy.check_checkpointable().is_ok());

    let uvm_map1 = env
        .vfs
        .mmap_device(
            &env.thread,
            &env.fds,
            uvm_fd1,
            &uvm_req(0x3000_0000, (2 << 20) - 100),
        )
        .unwrap();
    let uvm_map2 = env
        .vfs
        .mmap_device(
            &env.thread,
            &env.fds,
            uvm_fd2,
            &uvm_req(0x3100_0000, 2 << 20),
        )
        .unwrap();
    assert!(proxy.check_checkpointable().is_ok());

    let managed_map = env
        .vfs
        .mmap_device(
            &env.thread,
            &env.fds,
            uvm_fd1,
            &uvm_req(0x3200_0000, (64 << 20) - 123),
        )
        .unwrap();
    assert_eq!(
        proxy.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappings {
            guest_fd: uvm_gfd1,
            count: 2,
            bytes: 66 << 20,
        }]
    );

    drop(managed_map);
    assert!(proxy.check_checkpointable().is_ok());

    drop(uvm_map1);
    drop(uvm_map2);
    drop(ctl_map);
    assert!(proxy.check_checkpointable().is_ok());
}

#[test]
fn mmap_honors_quiesce_fence_drains_in_flight_and_refuses_standby() {
    let env = setup_vfs();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let proxy = Arc::new(
        NvidiaProxy::with_driver_version_str(
            MockNvidiaBroker::new(vec![]),
            vec![],
            CapabilityMask::DEFAULT_COMPUTE,
            "580.196.11",
            false,
        )
        .unwrap(),
    );
    let file = install_nvidia_devices_mappable(
        &env.vfs,
        &env.thread,
        &env.dev,
        Arc::clone(&proxy),
        Arc::new(BlockingRegistry {
            next: AtomicU32::new(1),
            gate: Mutex::new(Some((entered_tx, release_rx))),
        }),
    )
    .unwrap();

    let uvm_fd = env
        .vfs
        .open(
            &env.thread,
            env.fs_ctx,
            &env.fds,
            b"/dev/nvidia-uvm",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let uvm_gfd = proxy.passthrough().open_fds()[0].guest_fd;

    let q_bg = Arc::clone(&env.q);
    let vfs_bg = Arc::clone(&env.vfs);
    let fds_bg = Arc::clone(&env.fds);
    let mmap_thread = thread::spawn(move || {
        let t = q_bg.register();
        vfs_bg.mmap_device(&t, &fds_bg, uvm_fd, &uvm_req(0x3000_0000, 2 << 20))
    });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mmap did not reach registry");
    assert_eq!(proxy.passthrough().in_flight_tracker().in_flight_count(), 1);
    assert_eq!(proxy.gate().active_mutator_count(), 1);

    let proxy_q = Arc::clone(&proxy);
    let quiesce_thread =
        thread::spawn(move || proxy_q.quiesce_and_export_upgrade_state(Duration::from_secs(5)));

    let deadline = Instant::now() + Duration::from_secs(5);
    while !proxy.passthrough().in_flight_tracker().is_fenced() {
        assert!(Instant::now() < deadline, "quiesce did not arm fence");
        thread::yield_now();
    }

    assert_eq!(
        env.vfs
            .mmap_device(
                &env.thread,
                &env.fds,
                uvm_fd,
                &uvm_req(0x3100_0000, 2 << 20)
            )
            .unwrap_err(),
        Errno::EIO
    );

    release_tx.send(()).unwrap();
    let in_flight_map = mmap_thread.join().unwrap().unwrap();
    let exported = quiesce_thread.join().unwrap().unwrap();
    let exported_uvm = exported
        .open_fds
        .iter()
        .find(|f| f.guest_fd == uvm_gfd)
        .unwrap();
    assert!(exported_uvm.uvm_mappings_untracked);

    proxy.resume_after_aborted_upgrade();
    let resumed_map = env
        .vfs
        .mmap_device(
            &env.thread,
            &env.fds,
            uvm_fd,
            &uvm_req(0x3100_0000, 2 << 20),
        )
        .unwrap();
    drop(resumed_map);
    drop(in_flight_map);

    struct OpenGateOnDrop<'a>(&'a NvidiaProxy<MockNvidiaBroker>);
    impl Drop for OpenGateOnDrop<'_> {
        fn drop(&mut self) {
            self.0.open_gate();
        }
    }
    proxy.arm_gate_after_locks(true).unwrap();
    let gate_guard = OpenGateOnDrop(&proxy);
    let q_gate = Arc::clone(&env.q);
    let vfs_gate = Arc::clone(&env.vfs);
    let fds_gate = Arc::clone(&env.fds);
    let gated_thread = thread::spawn(move || {
        let t = q_gate.register();
        vfs_gate.mmap_device(&t, &fds_gate, uvm_fd, &uvm_req(0x3200_0000, 2 << 20))
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while proxy.gate().held_waiter_count() == 0 {
        assert!(Instant::now() < deadline, "mmap did not park on armed gate");
        thread::yield_now();
    }
    assert_eq!(proxy.passthrough().in_flight_tracker().in_flight_count(), 0);
    proxy
        .passthrough()
        .in_flight_tracker()
        .wait_quiesced_drain(Duration::from_millis(200))
        .unwrap();
    drop(gate_guard);
    drop(gated_thread.join().unwrap().unwrap());

    let handover = file
        .quiesce_and_export_handover(Duration::from_secs(2))
        .unwrap();
    let broker_b = MockNvidiaBroker::new(vec![]);
    for fd in &handover.proxy_state.open_fds {
        broker_b.insert_open_fd(fd.broker_fd, "/dev/nvidia-uvm");
    }
    let env_b = setup_vfs();
    let file_b = install_nvidia_devices_from_handover(
        &env_b.vfs,
        &env_b.thread,
        Some(&env_b.dev),
        broker_b,
        handover,
        Some(Arc::new(NoopRegistry(AtomicU32::new(1)))),
        |pe| Ok(GuestPin::new(pe.extent, pe.address_space, || {})),
    )
    .unwrap();
    let offset = AtomicU64::new(0);
    let ctx = FileOpContext {
        thread: &env_b.thread,
        file: Handle::INVALID,
        kind: NVIDIA_FILE_KIND,
        flags: OpenFlags::RDWR,
        mount: Handle::INVALID,
        dentry: Handle::INVALID,
        inode: Handle::INVALID,
        backend_id: u64::from(uvm_gfd.0),
        backend_aux: NODE_UVM,
        offset: &offset,
        fs: None,
    };
    assert_eq!(
        file_b
            .mmap(&ctx, &uvm_req(0x3300_0000, 2 << 20))
            .unwrap_err(),
        Errno::EIO
    );
    file_b.commit_active();
    drop(file_b.mmap(&ctx, &uvm_req(0x3300_0000, 2 << 20)).unwrap());
    file.mark_handed_over();
}
