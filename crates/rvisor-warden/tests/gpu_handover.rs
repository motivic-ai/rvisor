#![forbid(unsafe_code)]

//! End-to-end integration tests for `rvisor-warden::gpu_handover` (GPU Roadmap Step 13).
//!
//! Exercises:
//! 1. Live `rvisor-warden-gpuio::BrokerServer` Blue -> Green `RVHO` GPU handover over
//!    `UnixSocketHandoverTransport` (`SCM_RIGHTS`), verifying standby refusal before
//!    `Commit`, atomic broker epoch increment, `BackingRegistry` device FD transfer,
//!    zero broker FD closure when Blue drops its `NvidiaDeviceFile`, and continued
//!    Green active ioctl/open/release service.
//! 2. Pre-commit crash injection (`CrashPoint::GreenAfterReadyBeforeCommit`) and
//!    `on_staged` failure rollback, verifying Blue resumes service cleanly, Green
//!    leaks zero `BackingRegistry` device IDs, and the broker retains Blue as `Active`
//!    with all open descriptors intact.
//! 3. No-GPU sandbox pass-through (`has_gpu == false`).

#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use rvisor_kernel_fs::{FdTable, Filesystem, MemFs, MountFlags, Vfs};
#[cfg(unix)]
use rvisor_kernel_platform::host::BackingRegistry;
#[cfg(unix)]
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};
#[cfg(unix)]
use rvisor_protocol::{JobId, PlacementEpoch};
#[cfg(unix)]
use rvisor_warden::gpu_handover::{
    BlueGpuHandoverConfig, BlueGpuHandoverState, GpuHandoverTransport, GreenGpuHandoverConfig,
    handover_gpu_blue, handover_gpu_green,
};
#[cfg(unix)]
use rvisor_warden::handover_transport::UnixSocketHandoverTransport;
#[cfg(unix)]
use rvisor_warden_gpu::passthrough::{
    BrokerFdId, BrokerTransport, PassthroughError, TransientMapId, TransientMapping,
};
#[cfg(unix)]
use rvisor_warden_snapshot::{CrashInjector, HandoverPhase, LeaseFence};

#[cfg(unix)]
struct HostVfs {
    vfs: Arc<Vfs>,
    thread: RegisteredThread,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fs_ctx: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FsContext>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fds: Arc<FdTable>,
    dev: Arc<Filesystem>,
    _root: MemFs,
}

#[cfg(unix)]
fn host_vfs() -> HostVfs {
    static HOST: std::sync::OnceLock<rvisor_kernel_platform::host::PortableHost> =
        std::sync::OnceLock::new();
    let host = HOST.get_or_init(rvisor_kernel_platform::host::PortableHost::new);
    let _ = rvisor_kernel_core::init_host(host);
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

#[cfg(unix)]
struct NoopTransport;

#[cfg(unix)]
impl BrokerTransport for NoopTransport {
    fn open_device(&self, _path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        Err(PassthroughError::BrokerErrno {
            op: "open_device",
            errno: 38,
        })
    }
    fn close_fd(&self, _fd: BrokerFdId) -> Result<(), PassthroughError> {
        Ok(())
    }
    fn ioctl(
        &self,
        _fd: BrokerFdId,
        _request: u64,
        _arena_offset: u64,
        _param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        Err(PassthroughError::BrokerErrno {
            op: "ioctl",
            errno: 38,
        })
    }
    fn import_fd(&self, _external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        Err(PassthroughError::BrokerErrno {
            op: "import_fd",
            errno: 38,
        })
    }
    fn export_fd(&self, _fd: BrokerFdId) -> Result<u32, PassthroughError> {
        Err(PassthroughError::BrokerErrno {
            op: "export_fd",
            errno: 38,
        })
    }
    fn map_transient(
        &self,
        _extent: rvisor_kernel_core::ExtentRun,
        _prot: rvisor_kernel_core::Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        Err(PassthroughError::BrokerErrno {
            op: "map_transient",
            errno: 38,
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
        0
    }
    fn arena_capacity(&self) -> usize {
        0
    }
}

#[cfg(unix)]
impl GpuHandoverTransport for NoopTransport {
    fn commit_broker_active(&self) -> Result<u64, String> {
        Ok(2)
    }
}

#[cfg(unix)]
#[test]
fn no_gpu_sandbox_passthrough_commits_cleanly() {
    let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().unwrap();

    let blue_handle = thread::spawn(move || {
        let mut blue_state: BlueGpuHandoverState<NoopTransport> =
            BlueGpuHandoverState::new(None, None);
        let mut blue_fence = LeaseFence::new(PlacementEpoch(1));
        let res = handover_gpu_blue(
            &mut blue_state,
            &mut blue_tx,
            &mut blue_fence,
            &CrashInjector::none(),
            BlueGpuHandoverConfig {
                build_id: 1,
                min_compatible_build: 1,
                schema_epoch: 1,
                job_id: JobId::new(0, 10),
                placement_epoch: PlacementEpoch(1),
                handover_id: 1001,
                broker_socket_path: Vec::new(),
                quiesce_timeout: Duration::from_secs(5),
            },
        );
        (blue_state, res)
    });

    let green_vfs = host_vfs();
    let mut green_fence = LeaseFence::new(PlacementEpoch(1));
    let green_res = handover_gpu_green(
        &mut green_rx,
        &mut green_fence,
        &CrashInjector::none(),
        GreenGpuHandoverConfig {
            green_build_id: 2,
            vfs: &green_vfs.vfs,
            thread: &green_vfs.thread,
            dev_fs: Some(&green_vfs.dev),
            backing_registry: Some(Arc::new(BackingRegistry::new())),
            device_registry: None,
            connect_standby: Box::new(|_| Ok(NoopTransport)),
            pin_rebind: Box::new(|_| Err(PassthroughError::InvalidArgument("no pins".into()))),
            on_staged: Some(Box::new(|staged| {
                assert!(staged.device_file.is_none());
                assert!(staged.imported_device_ids.is_empty());
                assert!(staged.broker_socket_path.is_empty());
                Ok(())
            })),
        },
    );

    let (blue_state, blue_res) = blue_handle.join().unwrap();

    assert_eq!(blue_res.outcome.final_phase, HandoverPhase::BlueExited);
    assert!(blue_res.outcome.commit_sent);
    assert!(blue_res.outcome.ack_received);
    assert!(blue_res.outcome.exited_without_thaw);
    assert!(!blue_res.outcome.guest_owned_by_blue);
    assert_eq!(blue_res.exported_device_fds, 0);
    assert!(blue_res.lock_checks_passed > 0);
    assert!(blue_state.retired);
    assert!(!blue_state.quiesced);

    assert_eq!(green_res.outcome.final_phase, HandoverPhase::Committed);
    assert!(green_res.outcome.guest_owned_by_green);
    assert!(green_res.outcome.resumed);
    assert!(green_res.outcome.ack_sent);
    assert!(!green_res.aborted);
    assert!(green_res.lock_checks_passed > 0);
    let committed = green_res.committed.expect("committed no-gpu state");
    assert!(committed.device_file.is_none());
    assert!(committed.broker_epoch.is_none());
    assert!(committed.imported_device_ids.is_empty());
}

#[cfg(target_os = "linux")]
mod linux_live_broker {
    use std::fs::{self, File};
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use rvisor_kernel_abi::errno::Errno;
    use rvisor_kernel_fs::{FileOpContext, FileOps, GuestMemoryIo, IoctlFileContext, OpenFlags};
    use rvisor_kernel_platform::host::BackingRegistry;
    use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
    use rvisor_protocol::{JobId, PlacementEpoch};
    use rvisor_warden::gpu_handover::{
        BlueGpuHandoverConfig, BlueGpuHandoverState, GreenGpuHandoverConfig, attach_gpuio_standby,
        handover_gpu_blue, handover_gpu_green,
    };
    use rvisor_warden::handover_transport::UnixSocketHandoverTransport;
    use rvisor_warden_gpu::abi::constants as c;
    use rvisor_warden_gpu::abi::structs::{Nvos00Parameters, Nvos64Parameters};
    use rvisor_warden_gpu::abi::{NvHandle, NvP64};
    use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
    use rvisor_warden_gpu::chardev::{
        DeviceRegistry, NVIDIA_FILE_KIND, install_nvidia_devices_mappable,
    };
    use rvisor_warden_gpu::nvidia::{GpuUuid, HostGpuConfig, NV01_ROOT_CLIENT, NvidiaProxy};
    use rvisor_warden_gpu::passthrough::{BrokerRole, CapabilityMask, PassthroughError};
    use rvisor_warden_gpuio::{
        BrokerConfig, BrokerServer, BrokerShutdownHandle, FnExecutor, IoctlExecutor, WardenRole,
    };
    use rvisor_warden_snapshot::{
        CrashInjector, CrashPoint, HandoverError, HandoverPhase, LeaseFence,
    };

    use super::{HostVfs, host_vfs};

    const DRIVER_VERSION: &str = "580.196.11";
    const HOST_GPU_ID: u32 = 0x0000_0300;
    const HOST_GPU_MINOR: u32 = 0;
    const MEM_BASE: u64 = 0x10_0000;
    const NODE_CTL_AUX: u64 = u64::MAX;

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);
    static ARENA_SEQ: AtomicU64 = AtomicU64::new(0);

    fn next_arena_base() -> u64 {
        let idx = ARENA_SEQ.fetch_add(1, Ordering::Relaxed);
        0x0000_2B00_0000_0000u64 + idx * 0x0000_0010_0000_0000u64
    }

    const fn nv_iowr(nr: u32, size: usize) -> u64 {
        (3u64 << 30) | ((size as u64) << 16) | ((b'F' as u64) << 8) | (nr as u64)
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "rvisor-warden-gpu-handover-{tag}-{}-{n}",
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

    fn rm_fn_executor() -> Arc<dyn IoctlExecutor> {
        let next_client = Arc::new(AtomicU32::new(0xC1D0_0001));
        Arc::new(FnExecutor(move |_raw_fd, request, block: &mut [u8]| {
            let nr = (request & 0xFF) as u32;
            match nr {
                c::NV_ESC_RM_ALLOC => {
                    if block.len() < Nvos64Parameters::SIZE {
                        return Err(Errno::EINVAL.0);
                    }
                    let mut p = Nvos64Parameters::from_bytes(block).map_err(|_| Errno::EINVAL.0)?;
                    if p.h_class == NV01_ROOT_CLIENT && p.h_object_new.0 == 0 {
                        let h = next_client.fetch_add(1, Ordering::Relaxed);
                        p.h_root = NvHandle(h);
                        p.h_object_new = NvHandle(h);
                    }
                    p.status = 0;
                    block[..Nvos64Parameters::SIZE].copy_from_slice(&p.to_bytes());
                    Ok(0)
                }
                c::NV_ESC_RM_FREE => {
                    if block.len() < Nvos00Parameters::SIZE {
                        return Err(Errno::EINVAL.0);
                    }
                    let mut p = Nvos00Parameters::from_bytes(block).map_err(|_| Errno::EINVAL.0)?;
                    p.status = 0;
                    block[..Nvos00Parameters::SIZE].copy_from_slice(&p.to_bytes());
                    Ok(0)
                }
                _ => Ok(0),
            }
        }))
    }

    struct InProcessBroker {
        socket_path: PathBuf,
        dev_dir: PathBuf,
        shutdown: BrokerShutdownHandle,
        thread: Option<JoinHandle<()>>,
    }

    impl InProcessBroker {
        fn start(dir: &TempDir) -> Self {
            let dev_dir = dir.path().join("dev");
            fs::create_dir_all(&dev_dir).unwrap();
            for name in ["nvidiactl", "nvidia0", "nvidia-uvm"] {
                let status = Command::new("mkfifo")
                    .arg(dev_dir.join(name))
                    .status()
                    .expect("run mkfifo");
                assert!(status.success(), "mkfifo {name} failed");
            }
            let socket_path = dir.path().join("broker.sock");
            let mut cfg = BrokerConfig::new(&socket_path);
            cfg.arena_base = next_arena_base();
            cfg.arena_size = 2 * 1024 * 1024;
            cfg.allowed_prefixes = vec![dev_dir.clone()];
            let server = BrokerServer::bind_with_executor(cfg, rm_fn_executor())
                .expect("bind BrokerServer with FnExecutor");
            let shutdown = server.shutdown_handle();
            let thread = thread::spawn(move || {
                let _ = server.run();
            });
            Self {
                socket_path,
                dev_dir,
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

    struct BackingDeviceRegistry(Arc<BackingRegistry>);

    impl DeviceRegistry for BackingDeviceRegistry {
        fn register(&self, fd: OwnedFd) -> Result<u32, Errno> {
            self.0
                .register_device(fd)
                .map_err(|e| e.raw_os_error().map(Errno).unwrap_or(Errno::EINVAL))
        }

        fn unregister(&self, device_id: u32) {
            let _ = self.0.unregister_device(device_id);
        }
    }

    struct HostMemory(Mutex<Vec<u8>>);

    impl HostMemory {
        fn new() -> Self {
            Self(Mutex::new(vec![0u8; 0x1_0000]))
        }

        fn write(&self, addr: u64, data: &[u8]) {
            let off = (addr - MEM_BASE) as usize;
            let mut bytes = self.0.lock().unwrap();
            bytes[off..off + data.len()].copy_from_slice(data);
        }

        fn read(&self, addr: u64, len: usize) -> Vec<u8> {
            let off = (addr - MEM_BASE) as usize;
            let bytes = self.0.lock().unwrap();
            bytes[off..off + len].to_vec()
        }
    }

    impl GuestMemoryIo for HostMemory {
        fn copy_in(&self, addr: u64, dst: &mut [u8]) -> Result<(), Errno> {
            let off = addr.checked_sub(MEM_BASE).ok_or(Errno::EFAULT)? as usize;
            let bytes = self.0.lock().unwrap();
            dst.copy_from_slice(bytes.get(off..off + dst.len()).ok_or(Errno::EFAULT)?);
            Ok(())
        }

        fn copy_out(&self, addr: u64, src: &[u8]) -> Result<(), Errno> {
            let off = addr.checked_sub(MEM_BASE).ok_or(Errno::EFAULT)? as usize;
            let mut bytes = self.0.lock().unwrap();
            let dst = bytes.get_mut(off..off + src.len()).ok_or(Errno::EFAULT)?;
            dst.copy_from_slice(src);
            Ok(())
        }
    }

    fn host_gpu_config() -> HostGpuConfig {
        HostGpuConfig {
            host_minor: HOST_GPU_MINOR,
            host_gpu_id: HOST_GPU_ID,
            pci_domain: 0,
            pci_bus: 0x3b,
            pci_slot: 0,
            pci_function: 0,
            pci_vendor_id: 0x10DE,
            pci_device_id: 0x2B85,
            model_name: "RTX-Warden-Handover-Test".into(),
            driver_version: DRIVER_VERSION.into(),
            uuid: GpuUuid([0xBB; 16]),
            total_vram_bytes: 32 << 30,
            mig_slice: None,
            guest_uuid: None,
            guest_pci: None,
        }
    }

    fn synthetic_ioctl_ctx(backend_id: u64, backend_aux: u64) -> IoctlFileContext<'static> {
        IoctlFileContext {
            file: Handle::INVALID,
            kind: NVIDIA_FILE_KIND,
            flags: OpenFlags::RDWR,
            mount: Handle::INVALID,
            dentry: Handle::INVALID,
            inode: Handle::INVALID,
            backend_id,
            backend_aux,
            fs: None,
        }
    }

    fn synthetic_release_ctx<'a>(
        thread: &'a RegisteredThread,
        offset: &'a AtomicU64,
        backend_id: u64,
        backend_aux: u64,
    ) -> FileOpContext<'a> {
        FileOpContext {
            thread,
            file: Handle::INVALID,
            kind: NVIDIA_FILE_KIND,
            flags: OpenFlags::RDWR,
            mount: Handle::INVALID,
            dentry: Handle::INVALID,
            inode: Handle::INVALID,
            backend_id,
            backend_aux,
            offset,
            fs: None,
        }
    }

    fn alloc_root_client_via_vfs(env: &mut HostVfs, ctl_fd: u32, mem: &HostMemory) -> u32 {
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
        mem.write(MEM_BASE, &p.to_bytes());
        let req = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);
        let ret = env
            .vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, ctl_fd, req, MEM_BASE, mem)
            .expect("RM_ALLOC ioctl via VFS");
        assert_eq!(ret, 0);
        let reply = Nvos64Parameters::from_bytes(&mem.read(MEM_BASE, Nvos64Parameters::SIZE))
            .expect("decode RM_ALLOC reply");
        assert_eq!(reply.status, 0);
        assert_ne!(reply.h_object_new.0, 0);
        reply.h_object_new.0
    }

    fn register_dev_zero(reg: &BackingRegistry) -> (u32, u64) {
        let dev_zero = File::open("/dev/zero").expect("open /dev/zero");
        let expected_rdev = dev_zero.metadata().expect("stat /dev/zero").rdev();
        let dev_id = reg
            .register_device(OwnedFd::from(dev_zero))
            .expect("register /dev/zero char device");
        (dev_id, expected_rdev)
    }

    #[test]
    fn live_broker_blue_to_green_gpu_handover() {
        let tmp = TempDir::new("commit");
        let broker = InProcessBroker::start(&tmp);

        // 1. Set up Blue warden with live GpuioBrokerTransport, NvidiaDeviceFile, and BackingRegistry.
        let mut blue_vfs = host_vfs();
        let blue_reg = Arc::new(BackingRegistry::new());
        let (device_id, expected_rdev) = register_dev_zero(&blue_reg);

        let blue_transport =
            GpuioBrokerTransport::attach_active(&broker.socket_path).expect("Blue attach_active");
        let blue_epoch = blue_transport.epoch();
        let blue_proxy = Arc::new(
            NvidiaProxy::with_driver_version_str(
                blue_transport,
                vec![host_gpu_config()],
                CapabilityMask::DEFAULT_COMPUTE,
                DRIVER_VERSION,
                false,
            )
            .expect("Blue NvidiaProxy::with_driver_version_str")
            .with_dev_dir(broker.dev_dir.to_str().unwrap()),
        );
        let blue_dev = install_nvidia_devices_mappable(
            &blue_vfs.vfs,
            &blue_vfs.thread,
            &blue_vfs.dev,
            blue_proxy,
            Arc::new(BackingDeviceRegistry(Arc::clone(&blue_reg))),
        )
        .expect("Blue install_nvidia_devices_mappable");

        // Open `/dev/nvidiactl` and `/dev/nvidia0` on Blue and execute a live RM ioctl.
        let ctl_fd = blue_vfs
            .vfs
            .open(
                &blue_vfs.thread,
                blue_vfs.fs_ctx,
                &blue_vfs.fds,
                b"/dev/nvidiactl",
                OpenFlags::RDWR,
                0,
            )
            .expect("Blue open /dev/nvidiactl");
        let gpu0_fd = blue_vfs
            .vfs
            .open(
                &blue_vfs.thread,
                blue_vfs.fs_ctx,
                &blue_vfs.fds,
                b"/dev/nvidia0",
                OpenFlags::RDWR,
                0,
            )
            .expect("Blue open /dev/nvidia0");
        assert_ne!(ctl_fd, gpu0_fd);

        let mem = HostMemory::new();
        let client_before = alloc_root_client_via_vfs(&mut blue_vfs, ctl_fd, &mem);
        assert_ne!(client_before, 0);

        let expected_open_lease_fds = blue_dev.open_lease_fds();
        assert_eq!(expected_open_lease_fds.len(), 2);
        let ctl_backend_id = u64::from(expected_open_lease_fds[0]);
        let gpu0_backend_id = u64::from(expected_open_lease_fds[1]);
        let broker_fds_before = blue_dev
            .proxy()
            .passthrough()
            .broker()
            .get_state()
            .expect("Blue get_state")
            .fds
            .len();
        assert_eq!(broker_fds_before, 2);

        // 2. Run Blue and Green concurrently over UnixSocketHandoverTransport::pair().
        let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().unwrap();
        let socket_bytes = broker.socket_path.as_os_str().as_bytes().to_vec();
        let blue_reg_for_thread = Arc::clone(&blue_reg);
        let blue_dev_for_thread = Arc::clone(&blue_dev);
        // Drop the main-thread Arc to blue_dev so Blue's `exit_after_commit` drops the last
        // non-VFS reference, AND also drop blue_vfs after join to prove FdLease::drop is a no-op.
        drop(blue_dev);

        let blue_handle = thread::spawn(move || {
            let mut blue_state =
                BlueGpuHandoverState::new(Some(blue_dev_for_thread), Some(blue_reg_for_thread));
            let mut blue_fence = LeaseFence::new(PlacementEpoch(1));
            let res = handover_gpu_blue(
                &mut blue_state,
                &mut blue_tx,
                &mut blue_fence,
                &CrashInjector::none(),
                BlueGpuHandoverConfig {
                    build_id: 10,
                    min_compatible_build: 10,
                    schema_epoch: 1,
                    job_id: JobId::new(0, 42),
                    placement_epoch: PlacementEpoch(1),
                    handover_id: 2001,
                    broker_socket_path: socket_bytes,
                    quiesce_timeout: Duration::from_secs(5),
                },
            );
            (blue_state, res)
        });

        let green_vfs = host_vfs();
        let green_reg = Arc::new(BackingRegistry::new());
        let green_reg_for_cfg = Arc::clone(&green_reg);
        let expected_fds_for_hook = expected_open_lease_fds.clone();
        let mut green_fence = LeaseFence::new(PlacementEpoch(1));
        let green_vfs_for_hook = Arc::clone(&green_vfs.vfs);
        let green_fs_ctx = green_vfs.fs_ctx;
        let green_fds_for_hook = Arc::clone(&green_vfs.fds);
        let green_q = QuiescenceDomain::new();
        let hook_thread = green_q.register();

        let green_res = handover_gpu_green(
            &mut green_rx,
            &mut green_fence,
            &CrashInjector::none(),
            GreenGpuHandoverConfig {
                green_build_id: 11,
                vfs: &green_vfs.vfs,
                thread: &green_vfs.thread,
                dev_fs: Some(&green_vfs.dev),
                backing_registry: Some(Arc::clone(&green_reg_for_cfg)),
                device_registry: Some(Arc::new(BackingDeviceRegistry(Arc::clone(
                    &green_reg_for_cfg,
                )))),
                connect_standby: Box::new(attach_gpuio_standby),
                pin_rebind: Box::new(|_| {
                    Err(PassthroughError::InvalidArgument("no pins expected".into()))
                }),
                on_staged: Some(Box::new(move |staged| {
                    let dev = staged
                        .device_file
                        .as_ref()
                        .expect("staged Green NvidiaDeviceFile");
                    // Must be strictly in Standby before Commit.
                    assert_eq!(dev.proxy().passthrough().role(), BrokerRole::Standby);
                    assert_eq!(dev.open_lease_fds(), expected_fds_for_hook);
                    assert_eq!(staged.imported_device_ids, vec![device_id]);

                    // Standby MUST refuse ioctl before Commit.
                    let standby_mem = HostMemory::new();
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
                    standby_mem.write(MEM_BASE, &p.to_bytes());
                    let req = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);
                    let ioctl_res = dev.ioctl_with_memory(
                        &synthetic_ioctl_ctx(ctl_backend_id, NODE_CTL_AUX),
                        req,
                        MEM_BASE,
                        &standby_mem,
                    );
                    assert!(
                        ioctl_res.is_err(),
                        "standby NvidiaDeviceFile must refuse ioctl before Commit"
                    );

                    // Standby MUST also refuse opening a new device node before Commit.
                    let open_res = green_vfs_for_hook.open(
                        &hook_thread,
                        green_fs_ctx,
                        &green_fds_for_hook,
                        b"/dev/nvidiactl",
                        OpenFlags::RDWR,
                        0,
                    );
                    assert!(
                        open_res.is_err(),
                        "standby NvidiaDeviceFile must refuse open before Commit"
                    );
                    Ok(())
                })),
            },
        );

        let (blue_state, blue_res) = blue_handle.join().unwrap();

        // 3. Verify Blue retired cleanly and dropping Blue's entire VFS does NOT close broker FDs.
        assert_eq!(blue_res.outcome.final_phase, HandoverPhase::BlueExited);
        assert!(blue_res.outcome.commit_sent);
        assert!(blue_res.outcome.ack_received);
        assert!(blue_res.outcome.exited_without_thaw);
        assert!(!blue_res.outcome.guest_owned_by_blue);
        assert_eq!(blue_res.exported_device_fds, 1);
        assert!(blue_res.lock_checks_passed > 0);
        assert!(blue_state.retired);
        assert!(!blue_state.quiesced);
        assert!(blue_state.device_file.is_none());
        drop(blue_vfs);
        drop(blue_state);

        // 4. Verify Green committed, broker epoch incremented, and BackingRegistry transferred.
        assert_eq!(green_res.outcome.final_phase, HandoverPhase::Committed);
        assert!(green_res.outcome.guest_owned_by_green);
        assert!(green_res.outcome.resumed);
        assert!(green_res.outcome.ack_sent);
        assert!(!green_res.aborted);
        assert!(green_res.lock_checks_passed > 0);

        let committed = green_res.committed.expect("committed Green GPU state");
        assert_eq!(committed.broker_epoch, Some(blue_epoch + 1));
        assert_eq!(committed.imported_device_ids, vec![device_id]);

        let green_dev = committed.device_file.expect("committed NvidiaDeviceFile");
        assert_eq!(green_dev.proxy().passthrough().role(), BrokerRole::Active);

        // Verify Green's BackingRegistry has the exact transferred device_id and /dev/zero FD.
        let green_devices = green_reg.export_devices().expect("Green export_devices");
        assert_eq!(green_devices.len(), 1);
        assert_eq!(green_devices[0].0, device_id);
        let mut transferred_file = File::from(green_devices.into_iter().next().unwrap().1);
        assert_eq!(
            transferred_file.metadata().unwrap().rdev(),
            expected_rdev,
            "transferred BackingRegistry FD rdev mismatch"
        );
        let mut zeros = [0xFFu8; 16];
        transferred_file.read_exact(&mut zeros).unwrap();
        assert_eq!(zeros, [0u8; 16]);

        // Verify broker still holds BOTH open descriptors alive after Blue dropped its state!
        let broker_state = green_dev
            .proxy()
            .passthrough()
            .broker()
            .get_state()
            .expect("Green get_state");
        assert_eq!(broker_state.epoch, blue_epoch + 1);
        assert_eq!(broker_state.your_role, WardenRole::Active);
        assert_eq!(
            broker_state.fds.len(),
            2,
            "Blue drop must NOT close broker open FDs"
        );

        // 5. Verify Green continues serving ioctl, open, and release seamlessly:
        //    first allocate a second RM root client on the handed-over `/dev/nvidiactl` FD,
        //    then free the original `client_before` inherited from Blue's RM object tree.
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
        mem.write(MEM_BASE, &p.to_bytes());
        let req = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);
        let ret = green_dev
            .ioctl_with_memory(
                &synthetic_ioctl_ctx(ctl_backend_id, NODE_CTL_AUX),
                req,
                MEM_BASE,
                &mem,
            )
            .expect("Green post-commit RM_ALLOC ioctl");
        assert_eq!(ret, 0);
        let reply = Nvos64Parameters::from_bytes(&mem.read(MEM_BASE, Nvos64Parameters::SIZE))
            .expect("decode Green RM_ALLOC reply");
        assert_eq!(reply.status, 0);
        assert_ne!(reply.h_object_new.0, 0);
        assert_ne!(reply.h_object_new.0, client_before);

        let free_p = Nvos00Parameters {
            h_root: NvHandle(client_before),
            h_object_parent: NvHandle(client_before),
            h_object_old: NvHandle(client_before),
            status: 0,
        };
        mem.write(MEM_BASE, &free_p.to_bytes());
        let free_req = nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE);
        let free_ret = green_dev
            .ioctl_with_memory(
                &synthetic_ioctl_ctx(ctl_backend_id, NODE_CTL_AUX),
                free_req,
                MEM_BASE,
                &mem,
            )
            .expect("Green post-commit RM_FREE of Blue-allocated client");
        assert_eq!(free_ret, 0);

        // Open a fresh `/dev/nvidia0` on Green after commit.
        let extra_fd = green_vfs
            .vfs
            .open(
                &green_vfs.thread,
                green_vfs.fs_ctx,
                &green_vfs.fds,
                b"/dev/nvidia0",
                OpenFlags::RDWR,
                0,
            )
            .expect("Green post-commit open /dev/nvidia0");
        assert_eq!(
            green_dev
                .proxy()
                .passthrough()
                .broker()
                .get_state()
                .unwrap()
                .fds
                .len(),
            3
        );
        green_vfs
            .vfs
            .close(&green_vfs.thread, &green_vfs.fds, extra_fd)
            .expect("Green close extra fd");
        assert_eq!(
            green_dev
                .proxy()
                .passthrough()
                .broker()
                .get_state()
                .unwrap()
                .fds
                .len(),
            2
        );

        // Release the two handed-over FDs on Green and verify broker closes them cleanly.
        let offset = AtomicU64::new(0);
        green_dev.release(&synthetic_release_ctx(
            &green_vfs.thread,
            &offset,
            ctl_backend_id,
            NODE_CTL_AUX,
        ));
        green_dev.release(&synthetic_release_ctx(
            &green_vfs.thread,
            &offset,
            gpu0_backend_id,
            0,
        ));
        assert!(green_dev.open_lease_fds().is_empty());
        assert_eq!(
            green_dev
                .proxy()
                .passthrough()
                .broker()
                .get_state()
                .unwrap()
                .fds
                .len(),
            0
        );
    }

    fn run_pre_commit_abort_scenario(tag: &str, crash_after_ready: bool) {
        let tmp = TempDir::new(tag);
        let broker = InProcessBroker::start(&tmp);

        let mut blue_vfs = host_vfs();
        let blue_reg = Arc::new(BackingRegistry::new());
        let (_device_id, _) = register_dev_zero(&blue_reg);

        let blue_transport =
            GpuioBrokerTransport::attach_active(&broker.socket_path).expect("Blue attach_active");
        let blue_epoch = blue_transport.epoch();
        let blue_proxy = Arc::new(
            NvidiaProxy::with_driver_version_str(
                blue_transport,
                vec![host_gpu_config()],
                CapabilityMask::DEFAULT_COMPUTE,
                DRIVER_VERSION,
                false,
            )
            .expect("Blue NvidiaProxy::with_driver_version_str")
            .with_dev_dir(broker.dev_dir.to_str().unwrap()),
        );
        let blue_dev = install_nvidia_devices_mappable(
            &blue_vfs.vfs,
            &blue_vfs.thread,
            &blue_vfs.dev,
            blue_proxy,
            Arc::new(BackingDeviceRegistry(Arc::clone(&blue_reg))),
        )
        .expect("Blue install");

        let ctl_fd = blue_vfs
            .vfs
            .open(
                &blue_vfs.thread,
                blue_vfs.fs_ctx,
                &blue_vfs.fds,
                b"/dev/nvidiactl",
                OpenFlags::RDWR,
                0,
            )
            .expect("Blue open /dev/nvidiactl");
        let _gpu0_fd = blue_vfs
            .vfs
            .open(
                &blue_vfs.thread,
                blue_vfs.fs_ctx,
                &blue_vfs.fds,
                b"/dev/nvidia0",
                OpenFlags::RDWR,
                0,
            )
            .expect("Blue open /dev/nvidia0");

        let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().unwrap();
        let socket_bytes = broker.socket_path.as_os_str().as_bytes().to_vec();
        let blue_dev_for_thread = Arc::clone(&blue_dev);
        let blue_reg_for_thread = Arc::clone(&blue_reg);

        let blue_handle = thread::spawn(move || {
            let mut blue_state =
                BlueGpuHandoverState::new(Some(blue_dev_for_thread), Some(blue_reg_for_thread));
            let mut blue_fence = LeaseFence::new(PlacementEpoch(1));
            let res = handover_gpu_blue(
                &mut blue_state,
                &mut blue_tx,
                &mut blue_fence,
                &CrashInjector::none(),
                BlueGpuHandoverConfig {
                    build_id: 10,
                    min_compatible_build: 10,
                    schema_epoch: 1,
                    job_id: JobId::new(0, 99),
                    placement_epoch: PlacementEpoch(1),
                    handover_id: 3001,
                    broker_socket_path: socket_bytes,
                    quiesce_timeout: Duration::from_secs(5),
                },
            );
            (blue_state, res)
        });

        let green_vfs = host_vfs();
        let green_reg = Arc::new(BackingRegistry::new());
        let mut green_fence = LeaseFence::new(PlacementEpoch(1));
        let injector = if crash_after_ready {
            CrashInjector::at(CrashPoint::GreenAfterReadyBeforeCommit)
        } else {
            CrashInjector::none()
        };

        let green_res = handover_gpu_green(
            &mut green_rx,
            &mut green_fence,
            &injector,
            GreenGpuHandoverConfig {
                green_build_id: 11,
                vfs: &green_vfs.vfs,
                thread: &green_vfs.thread,
                dev_fs: Some(&green_vfs.dev),
                backing_registry: Some(Arc::clone(&green_reg)),
                device_registry: Some(Arc::new(BackingDeviceRegistry(Arc::clone(&green_reg)))),
                connect_standby: Box::new(attach_gpuio_standby),
                pin_rebind: Box::new(|_| {
                    Err(PassthroughError::InvalidArgument("no pins expected".into()))
                }),
                on_staged: if crash_after_ready {
                    None
                } else {
                    Some(Box::new(|_staged| {
                        Err(HandoverError::Callback("injected on_staged failure".into()))
                    }))
                },
            },
        );

        let (blue_state, blue_res) = blue_handle.join().unwrap();
        // Drop Green's VFS too to prove Green's aborted NvidiaDeviceFile never closes Blue's FDs!
        drop(green_vfs);

        // Verify Green aborted cleanly with ZERO leaked BackingRegistry device IDs.
        assert_eq!(green_res.outcome.final_phase, HandoverPhase::RolledBack);
        assert!(!green_res.outcome.guest_owned_by_green);
        assert!(!green_res.outcome.resumed);
        assert!(green_res.aborted);
        assert!(green_res.committed.is_none());
        assert!(
            green_reg.export_devices().unwrap().is_empty(),
            "Green BackingRegistry must have ZERO leaked device IDs after abort"
        );

        // Verify Blue rolled back cleanly and resumed active service.
        assert_eq!(blue_res.outcome.final_phase, HandoverPhase::RolledBack);
        assert!(blue_res.outcome.rolled_back);
        assert!(blue_res.outcome.guest_owned_by_blue);
        assert!(!blue_res.outcome.commit_sent);
        assert!(!blue_state.quiesced);
        assert!(!blue_state.retired);
        assert!(!blue_dev.is_handed_over());

        // Verify broker still has Blue as Active at the original epoch with all 2 open FDs intact.
        let broker_state = blue_dev
            .proxy()
            .passthrough()
            .broker()
            .get_state()
            .expect("Blue get_state after rollback");
        assert_eq!(broker_state.epoch, blue_epoch);
        assert_eq!(broker_state.your_role, WardenRole::Active);
        assert_eq!(
            broker_state.fds.len(),
            2,
            "Green abort must NOT close Blue's live broker descriptors"
        );

        // Verify Blue's NvidiaDeviceFile continues serving RM ioctls cleanly after rollback!
        let mem = HostMemory::new();
        let client_after = alloc_root_client_via_vfs(&mut blue_vfs, ctl_fd, &mem);
        assert_ne!(client_after, 0);
    }

    #[test]
    fn pre_commit_crash_injection_rolls_back_blue_and_aborts_green() {
        run_pre_commit_abort_scenario("crash-after-ready", true);
    }

    #[test]
    fn on_staged_failure_rolls_back_blue_and_aborts_green() {
        run_pre_commit_abort_scenario("on-staged-fail", false);
    }
}
