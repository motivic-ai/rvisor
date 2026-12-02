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
    let _ = rvisor_warden::runtime::ensure_host_initialized();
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
                0xC8 => {
                    const CARD_INFO_SIZE: usize = 72;
                    if block.len() == 32 * CARD_INFO_SIZE {
                        block.fill(0);
                        let e = &mut block[0..CARD_INFO_SIZE];
                        e[0] = 1;
                        e[8] = 0x3b;
                        e[12..14].copy_from_slice(&0x10DEu16.to_le_bytes());
                        e[14..16].copy_from_slice(&0x2B85u16.to_le_bytes());
                        e[16..20].copy_from_slice(&HOST_GPU_ID.to_le_bytes());
                        e[20..22].copy_from_slice(&43u16.to_le_bytes());
                        e[48..56].copy_from_slice(&(32u64 << 30).to_le_bytes());
                        e[56..60].copy_from_slice(&HOST_GPU_MINOR.to_le_bytes());
                        e[60..65].copy_from_slice(b"nvhst");
                    }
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

    #[test]
    fn refused_gpu_standby_attach_wrong_version_rolls_back_and_leaves_blue_and_broker_intact() {
        use rvisor_warden_gpuio::{
            AttachRole, BrokerError, FrameHeader, PROTOCOL_VERSION, Request, Response,
        };
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let tmp = TempDir::new("refused-standby-version");
        let broker = InProcessBroker::start(&tmp);

        let mut blue_vfs = host_vfs();
        let blue_reg = Arc::new(BackingRegistry::new());
        let (device_id, _) = register_dev_zero(&blue_reg);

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
                    job_id: JobId::new(0, 100),
                    placement_epoch: PlacementEpoch(1),
                    handover_id: 3002,
                    broker_socket_path: socket_bytes,
                    quiesce_timeout: Duration::from_secs(5),
                },
            );
            (blue_state, res)
        });

        let green_vfs = host_vfs();
        let green_reg = Arc::new(BackingRegistry::new());
        let green_reg_for_cb = Arc::clone(&green_reg);
        let mut green_fence = LeaseFence::new(PlacementEpoch(1));
        let bad_version = PROTOCOL_VERSION + 1;

        let green_res = handover_gpu_green::<GpuioBrokerTransport>(
            &mut green_rx,
            &mut green_fence,
            &CrashInjector::none(),
            GreenGpuHandoverConfig {
                green_build_id: 11,
                vfs: &green_vfs.vfs,
                thread: &green_vfs.thread,
                dev_fs: Some(&green_vfs.dev),
                backing_registry: Some(Arc::clone(&green_reg)),
                device_registry: Some(Arc::new(BackingDeviceRegistry(Arc::clone(&green_reg)))),
                connect_standby: Box::new(move |socket_path| {
                    let imported = green_reg_for_cb
                        .export_devices()
                        .expect("export green devices before standby attach");
                    assert_eq!(imported.len(), 1);
                    assert_eq!(imported[0].0, device_id);

                    let path = Path::new(std::ffi::OsStr::from_bytes(socket_path));
                    let mut stream = UnixStream::connect(path)
                        .map_err(|e| HandoverError::Callback(format!("connect broker: {e}")))?;
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(5))))
                        .map_err(|e| HandoverError::Callback(format!("set timeouts: {e}")))?;
                    let (mut hdr, payload) = Request::Attach {
                        role: AttachRole::Standby,
                    }
                    .encode(1)
                    .map_err(|e| HandoverError::Callback(e.to_string()))?;
                    hdr.version = bad_version;
                    stream
                        .write_all(&hdr.encode())
                        .and_then(|()| stream.write_all(&payload))
                        .map_err(|e| HandoverError::Callback(format!("write Attach: {e}")))?;

                    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                    stream
                        .read_exact(&mut hdr_buf)
                        .map_err(|e| HandoverError::Callback(format!("read reply header: {e}")))?;
                    let rhdr = FrameHeader::decode(&hdr_buf)
                        .map_err(|e| HandoverError::Callback(e.to_string()))?;
                    let mut rpayload = vec![0u8; rhdr.payload_len as usize];
                    stream
                        .read_exact(&mut rpayload)
                        .map_err(|e| HandoverError::Callback(format!("read reply payload: {e}")))?;
                    let resp = Response::decode(&rhdr, &rpayload)
                        .map_err(|e| HandoverError::Callback(e.to_string()))?;
                    match resp {
                        Response::Error {
                            code,
                            errno,
                            detail,
                        } => {
                            let broker_err = BrokerError::from_wire(code, errno, detail);
                            assert_eq!(
                                broker_err,
                                BrokerError::UnsupportedVersion {
                                    found: bad_version,
                                    expected: PROTOCOL_VERSION,
                                }
                            );
                            Err(HandoverError::Callback(format!(
                                "attach standby GpuioBrokerTransport at `{}` failed: {broker_err}",
                                path.display()
                            )))
                        }
                        other => Err(HandoverError::Callback(format!(
                            "unexpected reply to wrong-version Standby attach: {other:?}"
                        ))),
                    }
                }),
                pin_rebind: Box::new(|_| {
                    Err(PassthroughError::InvalidArgument("no pins expected".into()))
                }),
                on_staged: None,
            },
        );

        let (blue_state, blue_res) = blue_handle.join().unwrap();
        drop(green_vfs);

        assert_eq!(green_res.outcome.final_phase, HandoverPhase::RolledBack);
        assert!(green_res.outcome.rejected);
        assert!(!green_res.outcome.guest_owned_by_green);
        assert!(!green_res.outcome.resumed);
        assert!(green_res.aborted);
        assert!(green_res.committed.is_none());
        assert!(matches!(
            green_res.outcome.error,
            Some(HandoverError::Callback(ref msg)) if msg.contains("unsupported protocol version")
        ));
        assert!(
            green_reg.export_devices().unwrap().is_empty(),
            "Green BackingRegistry must unregister imported device IDs on refused standby attach"
        );

        assert_eq!(blue_res.outcome.final_phase, HandoverPhase::RolledBack);
        assert!(blue_res.outcome.rolled_back);
        assert!(blue_res.outcome.guest_owned_by_blue);
        assert!(!blue_res.outcome.commit_sent);
        assert!(!blue_state.quiesced);
        assert!(!blue_state.retired);
        assert!(!blue_dev.is_handed_over());

        let broker_state = blue_dev
            .proxy()
            .passthrough()
            .broker()
            .get_state()
            .expect("Blue get_state after rollback");
        assert_eq!(broker_state.epoch, blue_epoch);
        assert_eq!(broker_state.your_role, WardenRole::Active);
        assert!(broker_state.has_active);
        assert!(!broker_state.has_standby);
        assert_eq!(broker_state.fds.len(), 2);

        let mem = HostMemory::new();
        let client_after = alloc_root_client_via_vfs(&mut blue_vfs, ctl_fd, &mem);
        assert_ne!(client_after, 0);
    }

    struct CharUvmTransport(GpuioBrokerTransport);

    impl rvisor_warden_gpu::passthrough::BrokerTransport for CharUvmTransport {
        fn open_device(
            &self,
            host_path: &str,
            flags: u32,
        ) -> Result<rvisor_warden_gpu::passthrough::BrokerFdId, PassthroughError> {
            use std::os::fd::AsFd;
            if host_path.ends_with("nvidia-uvm") {
                let dev = File::open("/dev/zero").map_err(|e| PassthroughError::BrokerErrno {
                    op: "open_dev_zero",
                    errno: e.raw_os_error().unwrap_or(5),
                })?;
                return self.0.import_borrowed_fd(dev.as_fd());
            }
            self.0.open_device(host_path, flags)
        }
        fn close_fd(
            &self,
            fd: rvisor_warden_gpu::passthrough::BrokerFdId,
        ) -> Result<(), PassthroughError> {
            self.0.close_fd(fd)
        }
        fn ioctl(
            &self,
            fd: rvisor_warden_gpu::passthrough::BrokerFdId,
            request: u64,
            arena_offset: u64,
            param_buf: &mut [u8],
        ) -> Result<i32, PassthroughError> {
            self.0.ioctl(fd, request, arena_offset, param_buf)
        }
        fn import_fd(
            &self,
            local_fd_token: u32,
        ) -> Result<rvisor_warden_gpu::passthrough::BrokerFdId, PassthroughError> {
            self.0.import_fd(local_fd_token)
        }
        fn export_fd(
            &self,
            fd: rvisor_warden_gpu::passthrough::BrokerFdId,
        ) -> Result<u32, PassthroughError> {
            self.0.export_fd(fd)
        }
        fn export_device_fd(
            &self,
            fd: rvisor_warden_gpu::passthrough::BrokerFdId,
        ) -> Result<OwnedFd, PassthroughError> {
            self.0.export_device_fd(fd)
        }
        fn map_transient(
            &self,
            extent: rvisor_kernel_core::ExtentRun,
            prot: rvisor_kernel_core::Prot,
        ) -> Result<rvisor_warden_gpu::passthrough::TransientMapping, PassthroughError> {
            self.0.map_transient(extent, prot)
        }
        fn unmap_transient(
            &self,
            id: rvisor_warden_gpu::passthrough::TransientMapId,
        ) -> Result<(), PassthroughError> {
            self.0.unmap_transient(id)
        }
        fn arm_poll(
            &self,
            fd: rvisor_warden_gpu::passthrough::BrokerFdId,
            events: u32,
        ) -> Result<(), PassthroughError> {
            self.0.arm_poll(fd, events)
        }
        fn take_poll_latch(
            &self,
            fd: rvisor_warden_gpu::passthrough::BrokerFdId,
        ) -> Result<u32, PassthroughError> {
            self.0.take_poll_latch(fd)
        }
        fn arena_base(&self) -> u64 {
            self.0.arena_base()
        }
        fn arena_capacity(&self) -> usize {
            self.0.arena_capacity()
        }
    }

    impl rvisor_warden::gpu_handover::GpuHandoverTransport for CharUvmTransport {
        fn commit_broker_active(&self) -> Result<u64, String> {
            self.0.commit_active().map_err(|e| e.to_string())
        }
    }

    #[test]
    fn gpu_handover_with_mapped_uvm_descriptor_refuses_checkpoint_until_closed() {
        use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_SHARED, PROT_READ, PROT_WRITE};
        use rvisor_kernel_fs::MmapRequest;
        use rvisor_warden_gpu::object_tree::NonCheckpointableReason;
        use rvisor_warden_gpu::passthrough::{GuestFd, VirtualDeviceKind};

        for (tag, add_managed) in [("uvm-plain", false), ("uvm-managed", true)] {
            let tmp = TempDir::new(tag);
            let broker = InProcessBroker::start(&tmp);

            let blue_vfs = host_vfs();
            let blue_reg = Arc::new(BackingRegistry::new());
            let blue_transport = CharUvmTransport(
                GpuioBrokerTransport::attach_active(&broker.socket_path)
                    .expect("Blue attach_active"),
            );
            let blue_proxy = Arc::new(
                NvidiaProxy::with_driver_version_str(
                    blue_transport,
                    vec![host_gpu_config()],
                    CapabilityMask::DEFAULT_COMPUTE,
                    DRIVER_VERSION,
                    false,
                )
                .expect("Blue NvidiaProxy")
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

            let uvm_fd = blue_vfs
                .vfs
                .open(
                    &blue_vfs.thread,
                    blue_vfs.fs_ctx,
                    &blue_vfs.fds,
                    b"/dev/nvidia-uvm",
                    OpenFlags::RDWR,
                    0,
                )
                .expect("Blue open /dev/nvidia-uvm");
            let uvm_gfd: GuestFd = blue_dev
                .proxy()
                .passthrough()
                .open_fds()
                .into_iter()
                .find(|f| f.device_kind == VirtualDeviceKind::NvidiaUvm)
                .expect("open UVM guest_fd")
                .guest_fd;

            let uvm_req = |addr: u64, len: u64| MmapRequest {
                addr,
                len,
                prot: PROT_READ | PROT_WRITE,
                flags: MAP_SHARED | MAP_FIXED,
                offset: addr,
                page_size: 4096,
            };
            let plain_map = blue_vfs
                .vfs
                .mmap_device(
                    &blue_vfs.thread,
                    &blue_vfs.fds,
                    uvm_fd,
                    &uvm_req(0x3000_0000, 2 << 20),
                )
                .expect("Blue plain UVM mmap");
            let managed_map = add_managed.then(|| {
                blue_vfs
                    .vfs
                    .mmap_device(
                        &blue_vfs.thread,
                        &blue_vfs.fds,
                        uvm_fd,
                        &uvm_req(0x3200_0000, 64 << 20),
                    )
                    .expect("Blue managed UVM mmap")
            });
            if add_managed {
                assert_eq!(
                    blue_dev.proxy().check_checkpointable().unwrap_err(),
                    vec![NonCheckpointableReason::UvmMappings {
                        guest_fd: uvm_gfd,
                        count: 2,
                        bytes: 66 << 20,
                    }]
                );
            } else {
                assert!(blue_dev.proxy().check_checkpointable().is_ok());
            }

            let (mut blue_tx, mut green_rx) = UnixSocketHandoverTransport::pair().unwrap();
            let socket_bytes = broker.socket_path.as_os_str().as_bytes().to_vec();
            let blue_reg_bg = Arc::clone(&blue_reg);
            let blue_dev_bg = Arc::clone(&blue_dev);
            drop(blue_dev);

            let blue_handle = thread::spawn(move || {
                let mut blue_state =
                    BlueGpuHandoverState::new(Some(blue_dev_bg), Some(blue_reg_bg));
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
                        job_id: JobId::new(0, 77),
                        placement_epoch: PlacementEpoch(1),
                        handover_id: 4001 + u64::from(add_managed),
                        broker_socket_path: socket_bytes,
                        quiesce_timeout: Duration::from_secs(5),
                    },
                );
                (blue_state, res)
            });

            let green_vfs = host_vfs();
            let green_reg = Arc::new(BackingRegistry::new());
            let mut green_fence = LeaseFence::new(PlacementEpoch(1));
            let green_res = handover_gpu_green(
                &mut green_rx,
                &mut green_fence,
                &CrashInjector::none(),
                GreenGpuHandoverConfig {
                    green_build_id: 11,
                    vfs: &green_vfs.vfs,
                    thread: &green_vfs.thread,
                    dev_fs: Some(&green_vfs.dev),
                    backing_registry: Some(Arc::clone(&green_reg)),
                    device_registry: Some(Arc::new(BackingDeviceRegistry(Arc::clone(&green_reg)))),
                    connect_standby: Box::new(|p| attach_gpuio_standby(p).map(CharUvmTransport)),
                    pin_rebind: Box::new(|_| {
                        Err(PassthroughError::InvalidArgument("no pins".into()))
                    }),
                    on_staged: None,
                },
            );

            let (blue_state, blue_res) = blue_handle.join().unwrap();
            assert_eq!(blue_res.outcome.final_phase, HandoverPhase::BlueExited);
            assert_eq!(
                blue_res.exported_device_fds,
                if add_managed { 2 } else { 1 }
            );
            drop(managed_map);
            drop(plain_map);
            drop(blue_vfs);
            drop(blue_state);

            assert_eq!(green_res.outcome.final_phase, HandoverPhase::Committed);
            let committed = green_res.committed.expect("committed Green GPU state");
            assert_eq!(
                committed.imported_device_ids.len(),
                if add_managed { 2 } else { 1 }
            );
            let green_dev = committed.device_file.expect("committed NvidiaDeviceFile");
            assert_eq!(
                green_dev.proxy().check_checkpointable().unwrap_err(),
                vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
                    guest_fd: uvm_gfd,
                }]
            );

            let offset = AtomicU64::new(0);
            green_dev.release(&synthetic_release_ctx(
                &green_vfs.thread,
                &offset,
                u64::from(uvm_gfd.0),
                u64::MAX - 1,
            ));
            assert!(green_dev.proxy().check_checkpointable().is_ok());
        }
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    mod live_sandbox_gpu_handover {
        use std::sync::{Condvar, MutexGuard};
        use std::time::Instant;

        use rvisor_blob::{BlobStore, LocalDirStore};
        use rvisor_kernel_abi::elf::{
            ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
        };
        use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr};
        use rvisor_kernel_sys::TaskExit;
        use rvisor_protocol::HostArch;
        use rvisor_warden::fs_mount::SandboxFsConfig;
        use rvisor_warden::handover_transport::{
            BlueGpuLiveHandoverConfig, BlueLiveHandoverConfig, GreenDataHandoverConfig,
            GreenGpuLiveHandoverConfig, GreenLiveHandoverConfig,
            handover_live_sandbox_blue_with_gpu, handover_live_sandbox_green_with_gpu,
        };
        use rvisor_warden::image::ResolvedColdBoot;
        use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
        use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

        use super::*;
        use crate::NoopTransport;

        const CANARY_A: u64 = 0x1122_3344_5566_7788;
        const CANARY_B: u64 = 0xCAFE_BABE_DEAD_BEEF;

        struct ConsoleCapture {
            buf: Mutex<Vec<u8>>,
            cv: Condvar,
        }

        impl ConsoleCapture {
            fn push(&self, bytes: &[u8]) {
                let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
                g.extend_from_slice(bytes);
                self.cv.notify_all();
            }

            fn text(&self) -> String {
                let g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
                String::from_utf8_lossy(&g).into_owned()
            }

            fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
                let deadline = Instant::now() + timeout;
                let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
                while !String::from_utf8_lossy(&g).contains(needle) {
                    let now = Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    g = self
                        .cv
                        .wait_timeout(g, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                true
            }
        }

        struct ConsoleGuard {
            capture: Arc<ConsoleCapture>,
            _lock: MutexGuard<'static, ()>,
        }

        impl ConsoleGuard {
            fn install() -> Self {
                static LOCK: Mutex<()> = Mutex::new(());
                let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let capture = Arc::new(ConsoleCapture {
                    buf: Mutex::new(Vec::new()),
                    cv: Condvar::new(),
                });
                let sink = Arc::clone(&capture);
                set_console_sink(Some(Arc::new(move |bytes| sink.push(bytes))));
                Self {
                    capture,
                    _lock: lock,
                }
            }
        }

        impl Drop for ConsoleGuard {
            fn drop(&mut self) {
                set_console_sink(None);
            }
        }

        fn current_host_arch() -> HostArch {
            #[cfg(target_arch = "x86_64")]
            {
                HostArch::X86_64
            }
            #[cfg(target_arch = "aarch64")]
            {
                HostArch::Arm64
            }
        }

        fn build_handover_guest_elf(sleep_ms: u64) -> Vec<u8> {
            #[cfg(target_arch = "x86_64")]
            {
                build_x86_64_guest_elf(sleep_ms)
            }
            #[cfg(target_arch = "aarch64")]
            {
                build_aarch64_guest_elf(sleep_ms)
            }
        }

        #[cfg(target_arch = "x86_64")]
        fn build_x86_64_guest_elf(sleep_ms: u64) -> Vec<u8> {
            use rvisor_kernel_abi::elf::EM_X86_64;

            const BASE_VADDR: u64 = 0x0040_0000;
            const CODE_OFFSET: usize = 0x1000;

            let mut code: Vec<u8> = Vec::new();
            let mut rodata: Vec<u8> = Vec::new();
            let mut rodata_patches: Vec<(usize, usize)> = Vec::new();
            let mut branch_patches: Vec<(usize, usize)> = Vec::new();
            let mut labels: Vec<Option<usize>> = Vec::new();

            let new_label = |labels: &mut Vec<Option<usize>>| {
                let id = labels.len();
                labels.push(None);
                id
            };
            let add_rodata = |rodata: &mut Vec<u8>, bytes: &[u8]| {
                let off = rodata.len();
                rodata.extend_from_slice(bytes);
                off
            };
            let mov_r64_imm64 = |code: &mut Vec<u8>, reg: u8, imm: u64| {
                let rex = if reg >= 8 { 0x49 } else { 0x48 };
                code.extend_from_slice(&[rex, 0xB8 + (reg & 7)]);
                code.extend_from_slice(&imm.to_le_bytes());
            };
            let write_stdout = |code: &mut Vec<u8>,
                                rodata: &mut Vec<u8>,
                                rodata_patches: &mut Vec<(usize, usize)>,
                                msg: &[u8]| {
                let off = add_rodata(rodata, msg);
                mov_r64_imm64(code, 0, 1); // rax = SYS_write
                mov_r64_imm64(code, 7, 1); // rdi = fd 1
                code.extend_from_slice(&[0x48, 0x8D, 0x35]); // lea rsi, [rip + disp32]
                rodata_patches.push((code.len(), off));
                code.extend_from_slice(&[0, 0, 0, 0]);
                mov_r64_imm64(code, 2, msg.len() as u64); // rdx = len
                code.extend_from_slice(&[0x0F, 0x05]); // syscall
            };
            let exit_group = |code: &mut Vec<u8>, status: u64| {
                mov_r64_imm64(code, 0, 231); // rax = SYS_exit_group
                mov_r64_imm64(code, 7, status); // rdi = status
                code.extend_from_slice(&[0x0F, 0x05]); // syscall
                code.extend_from_slice(&[0x0F, 0x0B]); // ud2
            };

            let fail_label = new_label(&mut labels);

            mov_r64_imm64(&mut code, 3, CANARY_A);
            mov_r64_imm64(&mut code, 14, CANARY_B);
            code.extend_from_slice(&[0x41, 0x56]); // push r14

            write_stdout(&mut code, &mut rodata, &mut rodata_patches, b"READY\n");

            let tv_sec = sleep_ms / 1000;
            let tv_nsec = (sleep_ms % 1000) * 1_000_000;
            mov_r64_imm64(&mut code, 0, tv_nsec);
            code.push(0x50); // push rax
            mov_r64_imm64(&mut code, 0, tv_sec);
            code.push(0x50); // push rax
            code.extend_from_slice(&[0x48, 0x89, 0xE7]); // mov rdi, rsp
            code.extend_from_slice(&[0x31, 0xF6]); // xor esi, esi
            mov_r64_imm64(&mut code, 0, 35); // rax = SYS_nanosleep
            code.extend_from_slice(&[0x0F, 0x05]); // syscall
            code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16

            mov_r64_imm64(&mut code, 0, CANARY_A);
            code.extend_from_slice(&[0x48, 0x39, 0xC3]); // cmp rbx, rax
            code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
            branch_patches.push((code.len(), fail_label));
            code.extend_from_slice(&[0, 0, 0, 0]);

            mov_r64_imm64(&mut code, 0, CANARY_B);
            code.extend_from_slice(&[0x49, 0x39, 0xC6]); // cmp r14, rax
            code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
            branch_patches.push((code.len(), fail_label));
            code.extend_from_slice(&[0, 0, 0, 0]);

            code.push(0x59); // pop rcx
            code.extend_from_slice(&[0x48, 0x39, 0xC1]); // cmp rcx, rax
            code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
            branch_patches.push((code.len(), fail_label));
            code.extend_from_slice(&[0, 0, 0, 0]);

            write_stdout(
                &mut code,
                &mut rodata,
                &mut rodata_patches,
                b"HANDOVER_COMPLETE\n",
            );
            exit_group(&mut code, 0);

            labels[fail_label] = Some(code.len());
            exit_group(&mut code, 42);

            while !code.len().is_multiple_of(16) {
                code.push(0x90);
            }
            let rodata_start = code.len();
            for (patch_at, ro_off) in rodata_patches {
                let next_ip = (patch_at + 4) as i64;
                let target = (rodata_start + ro_off) as i64;
                let disp = (target - next_ip) as i32;
                code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
            }
            for (patch_at, lbl) in branch_patches {
                let next_ip = (patch_at + 4) as i64;
                let target = labels[lbl].expect("bound label") as i64;
                let disp = (target - next_ip) as i32;
                code[patch_at..patch_at + 4].copy_from_slice(&disp.to_le_bytes());
            }

            let total = CODE_OFFSET + code.len() + rodata.len();
            let mut elf = vec![0u8; total];
            let mut e_ident = [0u8; 16];
            e_ident[0..4].copy_from_slice(&ELF_MAGIC);
            e_ident[4] = ELFCLASS64;
            e_ident[5] = ELFDATA2LSB;
            e_ident[6] = EV_CURRENT;

            let ehdr = Elf64Ehdr {
                e_ident,
                e_type: ET_EXEC,
                e_machine: EM_X86_64,
                e_version: u32::from(EV_CURRENT),
                e_entry: BASE_VADDR + CODE_OFFSET as u64,
                e_phoff: ELF64_EHDR_SIZE as u64,
                e_shoff: 0,
                e_flags: 0,
                e_ehsize: ELF64_EHDR_SIZE as u16,
                e_phentsize: ELF64_PHDR_SIZE as u16,
                e_phnum: 1,
                e_shentsize: 0,
                e_shnum: 0,
                e_shstrndx: 0,
            };
            let phdr = Elf64Phdr {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: BASE_VADDR,
                p_paddr: BASE_VADDR,
                p_filesz: total as u64,
                p_memsz: total as u64,
                p_align: 4096,
            };
            elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
            elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE]
                .copy_from_slice(&phdr.to_bytes());
            elf[CODE_OFFSET..CODE_OFFSET + code.len()].copy_from_slice(&code);
            elf[CODE_OFFSET + code.len()..].copy_from_slice(&rodata);
            elf
        }

        #[cfg(target_arch = "aarch64")]
        fn build_aarch64_guest_elf(sleep_ms: u64) -> Vec<u8> {
            use rvisor_kernel_abi::elf::EM_AARCH64;

            const BASE_VADDR: u64 = 0x0040_0000;
            const CODE_OFFSET: usize = 0x1000;

            let mut code: Vec<u32> = Vec::new();
            let mut data: Vec<u8> = Vec::new();
            let mut adr_fixups: Vec<(usize, usize)> = Vec::new();
            let mut bne_fixups: Vec<(usize, usize)> = Vec::new();
            let mut labels: Vec<Option<usize>> = Vec::new();

            let movz = |code: &mut Vec<u32>, rd: u32, imm: u16, shift: u32| {
                code.push(0xD280_0000 | ((shift / 16) << 21) | (u32::from(imm) << 5) | rd);
            };
            let movk = |code: &mut Vec<u32>, rd: u32, imm: u16, shift: u32| {
                code.push(0xF280_0000 | ((shift / 16) << 21) | (u32::from(imm) << 5) | rd);
            };
            let mov_imm64 = |code: &mut Vec<u32>, rd: u32, val: u64| {
                movz(code, rd, (val & 0xFFFF) as u16, 0);
                movk(code, rd, ((val >> 16) & 0xFFFF) as u16, 16);
                movk(code, rd, ((val >> 32) & 0xFFFF) as u16, 32);
                movk(code, rd, ((val >> 48) & 0xFFFF) as u16, 48);
            };
            let add_data = |data: &mut Vec<u8>, bytes: &[u8]| {
                while !data.len().is_multiple_of(8) {
                    data.push(0);
                }
                let off = data.len();
                data.extend_from_slice(bytes);
                off
            };
            let adr =
                |code: &mut Vec<u32>, fixups: &mut Vec<(usize, usize)>, rd: u32, off: usize| {
                    fixups.push((code.len(), off));
                    code.push(0x1000_0000 | rd);
                };
            let svc = |code: &mut Vec<u32>, nr: u16| {
                movz(code, 8, nr, 0);
                code.push(0xD400_0001);
            };
            let write_stdout = |code: &mut Vec<u32>,
                                data: &mut Vec<u8>,
                                fixups: &mut Vec<(usize, usize)>,
                                msg: &[u8]| {
                let off = add_data(data, msg);
                movz(code, 0, 1, 0);
                adr(code, fixups, 1, off);
                movz(code, 2, msg.len() as u16, 0);
                svc(code, 64);
            };

            let fail_label = {
                let id = labels.len();
                labels.push(None);
                id
            };

            mov_imm64(&mut code, 19, CANARY_A);
            mov_imm64(&mut code, 20, CANARY_B);
            code.push(0xD100_43FF); // sub sp, sp, #16
            code.push(0xF900_03F4); // str x20, [sp]
            write_stdout(&mut code, &mut data, &mut adr_fixups, b"READY\n");

            let mut ts = [0u8; 16];
            ts[0..8].copy_from_slice(&(sleep_ms / 1000).to_le_bytes());
            ts[8..16].copy_from_slice(&((sleep_ms % 1000) * 1_000_000).to_le_bytes());
            let ts_off = add_data(&mut data, &ts);
            adr(&mut code, &mut adr_fixups, 0, ts_off);
            movz(&mut code, 1, 0, 0);
            svc(&mut code, 101); // nanosleep

            mov_imm64(&mut code, 9, CANARY_A);
            code.push(0xEB00_001F | (9 << 16) | (19 << 5)); // cmp x19, x9
            bne_fixups.push((code.len(), fail_label));
            code.push(0x5400_0001); // b.ne

            mov_imm64(&mut code, 9, CANARY_B);
            code.push(0xEB00_001F | (9 << 16) | (20 << 5)); // cmp x20, x9
            bne_fixups.push((code.len(), fail_label));
            code.push(0x5400_0001); // b.ne

            code.push(0xF940_03EB); // ldr x11, [sp]
            code.push(0xEB00_001F | (9 << 16) | (11 << 5)); // cmp x11, x9
            bne_fixups.push((code.len(), fail_label));
            code.push(0x5400_0001); // b.ne

            write_stdout(
                &mut code,
                &mut data,
                &mut adr_fixups,
                b"HANDOVER_COMPLETE\n",
            );
            movz(&mut code, 0, 0, 0);
            svc(&mut code, 94); // exit_group(0)

            labels[fail_label] = Some(code.len());
            movz(&mut code, 0, 42, 0);
            svc(&mut code, 94); // exit_group(42)

            let data_start = code.len() * 4;
            for &(at, off) in &adr_fixups {
                let imm = (data_start + off - at * 4) as u32;
                code[at] |= ((imm & 3) << 29) | (((imm >> 2) & 0x7_FFFF) << 5);
            }
            for &(at, lbl) in &bne_fixups {
                let target = labels[lbl].expect("bound label") as i64;
                let imm19 = (target - at as i64) as u32 & 0x7_FFFF;
                code[at] |= imm19 << 5;
            }

            let total = CODE_OFFSET + data_start + data.len();
            let mut elf = vec![0u8; total];
            let mut e_ident = [0u8; 16];
            e_ident[0..4].copy_from_slice(&ELF_MAGIC);
            e_ident[4] = ELFCLASS64;
            e_ident[5] = ELFDATA2LSB;
            e_ident[6] = EV_CURRENT;

            let ehdr = Elf64Ehdr {
                e_ident,
                e_type: ET_EXEC,
                e_machine: EM_AARCH64,
                e_version: u32::from(EV_CURRENT),
                e_entry: BASE_VADDR + CODE_OFFSET as u64,
                e_phoff: ELF64_EHDR_SIZE as u64,
                e_shoff: 0,
                e_flags: 0,
                e_ehsize: ELF64_EHDR_SIZE as u16,
                e_phentsize: ELF64_PHDR_SIZE as u16,
                e_phnum: 1,
                e_shentsize: 0,
                e_shnum: 0,
                e_shstrndx: 0,
            };
            let phdr = Elf64Phdr {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: BASE_VADDR,
                p_paddr: BASE_VADDR,
                p_filesz: total as u64,
                p_memsz: total as u64,
                p_align: 4096,
            };
            elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
            elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE]
                .copy_from_slice(&phdr.to_bytes());
            for (i, insn) in code.iter().enumerate() {
                let at = CODE_OFFSET + i * 4;
                elf[at..at + 4].copy_from_slice(&insn.to_le_bytes());
            }
            elf[CODE_OFFSET + data_start..].copy_from_slice(&data);
            elf
        }

        fn cold_boot(elf_bytes: Vec<u8>) -> ResolvedColdBoot {
            ResolvedColdBoot {
                elf_bytes,
                argv: vec![b"/gpu-handover-guest".to_vec()],
                envp: Vec::new(),
                execfn: b"/gpu-handover-guest".to_vec(),
                rootfs: None,
                tty: false,
            }
        }

        #[test]
        fn live_sandbox_blue_to_green_gpu_handover_commits_and_advances_broker_epoch() {
            let console = ConsoleGuard::install();
            let tmp = TempDir::new("live-sb-commit");
            let broker = InProcessBroker::start(&tmp);
            let store: Arc<dyn BlobStore> = Arc::new(
                LocalDirStore::open(tmp.path().join("blobs")).expect("open LocalDirStore"),
            );

            let job_id = JobId::new(1, 9101);
            let backend = PlatformBackend::host_default();

            // 1. Set up Blue GPU broker + NvidiaDeviceFile + BackingRegistry.
            let mut blue_vfs = host_vfs();
            let blue_reg = Arc::new(BackingRegistry::new());
            let (device_id, expected_rdev) = register_dev_zero(&blue_reg);

            let blue_transport = GpuioBrokerTransport::attach_active(&broker.socket_path)
                .expect("Blue attach_active");
            let blue_epoch = blue_transport.epoch();
            assert_eq!(blue_epoch, 1);
            let blue_proxy = Arc::new(
                NvidiaProxy::with_driver_version_str(
                    blue_transport,
                    vec![host_gpu_config()],
                    CapabilityMask::DEFAULT_COMPUTE,
                    DRIVER_VERSION,
                    false,
                )
                .expect("Blue NvidiaProxy")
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

            let mem = HostMemory::new();
            let client_before = alloc_root_client_via_vfs(&mut blue_vfs, ctl_fd, &mem);
            let expected_open_lease_fds = blue_dev.open_lease_fds();
            assert_eq!(expected_open_lease_fds.len(), 2);
            let ctl_backend_id = u64::from(expected_open_lease_fds[0]);

            // 2. Launch live guest sandbox on Blue.
            let mut blue_sb = RunningSandbox::launch_on_backend(
                backend,
                cold_boot(build_handover_guest_elf(400)),
            )
            .expect("launch Blue sandbox");
            assert!(
                console.capture.wait_for("READY\n", Duration::from_secs(10)),
                "Blue guest did not emit READY; console={:?}",
                console.capture.text()
            );

            // 3. Drive live Blue -> Green handover with GPU broker over Unix socketpair.
            let (mut blue_tx, mut green_rx) =
                UnixSocketHandoverTransport::pair().expect("UnixSocketHandoverTransport::pair");
            let green_store = Arc::clone(&store);
            let green_reg = Arc::new(BackingRegistry::new());
            let green_reg_for_thread = Arc::clone(&green_reg);
            let expected_fds_for_hook = expected_open_lease_fds.clone();

            let green_handle = thread::spawn(move || {
                let green_vfs = host_vfs();
                let mut green_fence = LeaseFence::new(PlacementEpoch(20));
                let res = handover_live_sandbox_green_with_gpu(
                    &green_store,
                    &mut green_rx,
                    &mut green_fence,
                    &CrashInjector::none(),
                    GreenGpuLiveHandoverConfig {
                        base: GreenLiveHandoverConfig {
                            green_build_id: 11,
                            backend,
                            restore_options: RestoreOptions::resume(2),
                        },
                        data: GreenDataHandoverConfig {
                            fs_config: SandboxFsConfig::default(),
                            guardian: None,
                            now_wall_ms: None,
                        },
                        gpu: Some(GreenGpuHandoverConfig {
                            green_build_id: 11,
                            vfs: &green_vfs.vfs,
                            thread: &green_vfs.thread,
                            dev_fs: Some(&green_vfs.dev),
                            backing_registry: Some(Arc::clone(&green_reg_for_thread)),
                            device_registry: Some(Arc::new(BackingDeviceRegistry(Arc::clone(
                                &green_reg_for_thread,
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
                                assert_eq!(dev.proxy().passthrough().role(), BrokerRole::Standby);
                                assert_eq!(dev.open_lease_fds(), expected_fds_for_hook);
                                assert_eq!(staged.imported_device_ids, vec![device_id]);
                                Ok(())
                            })),
                        }),
                    },
                );
                (res, green_vfs)
            });

            let snapshotter = blue_sb.live_snapshotter();
            let socket_bytes = broker.socket_path.as_os_str().as_bytes().to_vec();
            let mut blue_gpu_state =
                BlueGpuHandoverState::new(Some(blue_dev), Some(Arc::clone(&blue_reg)));
            let mut blue_fence = LeaseFence::new(PlacementEpoch(20));
            let blue_res = handover_live_sandbox_blue_with_gpu(
                &snapshotter,
                &store,
                &mut blue_tx,
                &mut blue_fence,
                &CrashInjector::none(),
                BlueGpuLiveHandoverConfig {
                    base: BlueLiveHandoverConfig {
                        build_id: 10,
                        min_compatible_build: 10,
                        schema_epoch: 1,
                        job_id,
                        placement_epoch: PlacementEpoch(20),
                        handover_id: 91_001,
                        capture_options: CaptureOptions::durable_full(job_id, current_host_arch()),
                        table_images: Vec::new(),
                        external_fds: Vec::new(),
                    },
                    data_snapshot: None,
                    broker_socket_path: socket_bytes,
                    quiesce_timeout: Duration::from_secs(5),
                },
                Some(&mut blue_gpu_state),
            )
            .expect("handover_live_sandbox_blue_with_gpu");

            let (mut green_res, _green_vfs) = green_handle.join().expect("green thread");

            // 4. Verify Blue retired and dropping Blue's state never revokes Green's broker.
            assert!(blue_res.outcome.error.is_none());
            assert!(blue_res.outcome.commit_sent && blue_res.outcome.ack_received);
            assert!(!blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.rolled_back);
            assert!(blue_gpu_state.retired && !blue_gpu_state.quiesced);
            assert!(blue_gpu_state.device_file.is_none());
            drop(blue_vfs);
            drop(blue_gpu_state);

            let blue_comp = blue_sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("Blue exits after SIGKILL");
            assert_eq!(blue_comp.live_frames_after_teardown, 0);
            assert_ne!(blue_comp.result, Ok(TaskExit::GroupExited(0)));

            // 5. Verify Green committed, guest completes with exit 0, and broker epoch advanced 1 -> 2.
            assert!(green_res.handover.outcome.error.is_none());
            assert!(
                green_res.handover.outcome.guest_owned_by_green
                    && green_res.handover.outcome.resumed
                    && green_res.handover.outcome.ack_sent
            );
            assert!(!green_res.aborted);

            let (mut green_sb, restore_info) =
                green_res.handover.sandbox.take().expect("Green sandbox");
            assert_eq!(restore_info.effective_job_id, job_id);
            let green_comp = green_sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("Green guest exits");
            assert_eq!(
                green_comp.result,
                Ok(TaskExit::GroupExited(0)),
                "Green guest failed; console={:?}",
                console.capture.text()
            );
            assert_eq!(green_comp.live_frames_after_teardown, 0);

            let full_console = console.capture.text();
            assert_eq!(full_console.matches("READY\n").count(), 1);
            assert_eq!(full_console.matches("HANDOVER_COMPLETE\n").count(), 1);

            let committed_gpu = green_res
                .gpu_committed
                .take()
                .expect("committed Green GPU state");
            assert_eq!(committed_gpu.broker_epoch, Some(blue_epoch + 1));
            assert_eq!(committed_gpu.imported_device_ids, vec![device_id]);

            let green_dev = committed_gpu.device_file.expect("Green NvidiaDeviceFile");
            assert_eq!(green_dev.proxy().passthrough().role(), BrokerRole::Active);

            // Verify transferred BackingRegistry device FD matches /dev/zero.
            let green_devices = green_reg.export_devices().expect("Green export_devices");
            assert_eq!(green_devices.len(), 1);
            assert_eq!(green_devices[0].0, device_id);
            let transferred_file = File::from(green_devices.into_iter().next().unwrap().1);
            assert_eq!(transferred_file.metadata().unwrap().rdev(), expected_rdev);

            // Verify broker epoch 2, Active role, and both FDs alive after Blue dropped.
            let broker_state = green_dev
                .proxy()
                .passthrough()
                .broker()
                .get_state()
                .expect("Green broker get_state");
            assert_eq!(broker_state.epoch, 2);
            assert_eq!(broker_state.your_role, WardenRole::Active);
            assert_eq!(broker_state.fds.len(), 2);

            // Verify Green serves live ioctls (RM_ALLOC + RM_FREE of Blue's client).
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
                .expect("Green live RM_ALLOC ioctl");
            assert_eq!(ret, 0);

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
                .expect("Green live RM_FREE ioctl");
            assert_eq!(free_ret, 0);
        }

        #[test]
        fn live_sandbox_gpu_handover_crash_rollback_resumes_blue_on_original_epoch() {
            let console = ConsoleGuard::install();
            let tmp = TempDir::new("live-sb-rollback");
            let broker = InProcessBroker::start(&tmp);
            let store: Arc<dyn BlobStore> = Arc::new(
                LocalDirStore::open(tmp.path().join("blobs")).expect("open LocalDirStore"),
            );

            let job_id = JobId::new(1, 9102);
            let backend = PlatformBackend::host_default();

            let mut blue_vfs = host_vfs();
            let blue_reg = Arc::new(BackingRegistry::new());
            let (_device_id, _) = register_dev_zero(&blue_reg);

            let blue_transport = GpuioBrokerTransport::attach_active(&broker.socket_path)
                .expect("Blue attach_active");
            let blue_epoch = blue_transport.epoch();
            assert_eq!(blue_epoch, 1);
            let blue_proxy = Arc::new(
                NvidiaProxy::with_driver_version_str(
                    blue_transport,
                    vec![host_gpu_config()],
                    CapabilityMask::DEFAULT_COMPUTE,
                    DRIVER_VERSION,
                    false,
                )
                .expect("Blue NvidiaProxy")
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

            let mut blue_sb = RunningSandbox::launch_on_backend(
                backend,
                cold_boot(build_handover_guest_elf(400)),
            )
            .expect("launch Blue sandbox");
            assert!(
                console.capture.wait_for("READY\n", Duration::from_secs(10)),
                "Blue guest did not emit READY; console={:?}",
                console.capture.text()
            );

            let (mut blue_tx, mut green_rx) =
                UnixSocketHandoverTransport::pair().expect("UnixSocketHandoverTransport::pair");
            let green_store = Arc::clone(&store);
            let green_reg = Arc::new(BackingRegistry::new());
            let green_reg_for_thread = Arc::clone(&green_reg);
            let green_injector = CrashInjector::at(CrashPoint::GreenAfterReadyBeforeCommit);
            let green_inj_check = green_injector.clone();

            let green_handle = thread::spawn(move || {
                let green_vfs = host_vfs();
                let mut green_fence = LeaseFence::new(PlacementEpoch(21));
                let res = handover_live_sandbox_green_with_gpu(
                    &green_store,
                    &mut green_rx,
                    &mut green_fence,
                    &green_injector,
                    GreenGpuLiveHandoverConfig {
                        base: GreenLiveHandoverConfig {
                            green_build_id: 11,
                            backend,
                            restore_options: RestoreOptions::resume(2),
                        },
                        data: GreenDataHandoverConfig {
                            fs_config: SandboxFsConfig::default(),
                            guardian: None,
                            now_wall_ms: None,
                        },
                        gpu: Some(GreenGpuHandoverConfig {
                            green_build_id: 11,
                            vfs: &green_vfs.vfs,
                            thread: &green_vfs.thread,
                            dev_fs: Some(&green_vfs.dev),
                            backing_registry: Some(Arc::clone(&green_reg_for_thread)),
                            device_registry: Some(Arc::new(BackingDeviceRegistry(Arc::clone(
                                &green_reg_for_thread,
                            )))),
                            connect_standby: Box::new(attach_gpuio_standby),
                            pin_rebind: Box::new(|_| {
                                Err(PassthroughError::InvalidArgument("no pins expected".into()))
                            }),
                            on_staged: None,
                        }),
                    },
                );
                drop(green_rx);
                drop(green_vfs);
                res
            });

            let snapshotter = blue_sb.live_snapshotter();
            let socket_bytes = broker.socket_path.as_os_str().as_bytes().to_vec();
            let mut blue_gpu_state =
                BlueGpuHandoverState::new(Some(Arc::clone(&blue_dev)), Some(Arc::clone(&blue_reg)));
            let mut blue_fence = LeaseFence::new(PlacementEpoch(21));
            let blue_res = handover_live_sandbox_blue_with_gpu(
                &snapshotter,
                &store,
                &mut blue_tx,
                &mut blue_fence,
                &CrashInjector::none(),
                BlueGpuLiveHandoverConfig {
                    base: BlueLiveHandoverConfig {
                        build_id: 10,
                        min_compatible_build: 10,
                        schema_epoch: 1,
                        job_id,
                        placement_epoch: PlacementEpoch(21),
                        handover_id: 91_002,
                        capture_options: CaptureOptions::durable_full(job_id, current_host_arch()),
                        table_images: Vec::new(),
                        external_fds: Vec::new(),
                    },
                    data_snapshot: None,
                    broker_socket_path: socket_bytes,
                    quiesce_timeout: Duration::from_secs(5),
                },
                Some(&mut blue_gpu_state),
            )
            .expect("handover_live_sandbox_blue_with_gpu");
            drop(blue_tx);

            let green_res = green_handle.join().expect("green thread");

            // Verify Green crashed & aborted cleanly with zero leaked device IDs.
            assert_eq!(
                green_inj_check.triggered(),
                vec![CrashPoint::GreenAfterReadyBeforeCommit]
            );
            assert_eq!(
                green_res.handover.outcome.final_phase,
                HandoverPhase::RolledBack
            );
            assert!(!green_res.handover.outcome.resumed);
            assert!(!green_res.handover.outcome.guest_owned_by_green);
            assert!(green_res.handover.sandbox.is_none());
            assert!(green_res.gpu_committed.is_none());
            assert!(green_res.aborted);
            assert!(
                green_reg.export_devices().unwrap().is_empty(),
                "Green BackingRegistry must leak zero device IDs on rollback"
            );

            // Verify Blue rolled back, resumed GPU chardevs, and stayed Active on epoch 1.
            assert!(blue_res.outcome.guest_owned_by_blue);
            assert!(blue_res.outcome.rolled_back);
            assert!(!blue_res.outcome.commit_sent);
            assert!(!blue_gpu_state.quiesced);
            assert!(!blue_gpu_state.retired);
            assert!(!blue_dev.is_handed_over());

            let broker_state = blue_dev
                .proxy()
                .passthrough()
                .broker()
                .get_state()
                .expect("Blue broker get_state after rollback");
            assert_eq!(broker_state.epoch, blue_epoch);
            assert_eq!(broker_state.your_role, WardenRole::Active);
            assert_eq!(broker_state.fds.len(), 2);

            // Blue continues serving live RM ioctls after rollback.
            let mem = HostMemory::new();
            let client_after = alloc_root_client_via_vfs(&mut blue_vfs, ctl_fd, &mem);
            assert_ne!(client_after, 0);

            // Blue's thawed guest completes cleanly with exit 0.
            let blue_comp = blue_sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("Blue guest completes after rollback");
            assert_eq!(
                blue_comp.result,
                Ok(TaskExit::GroupExited(0)),
                "Blue guest failed after rollback; console={:?}",
                console.capture.text()
            );
            assert_eq!(blue_comp.live_frames_after_teardown, 0);

            let full_console = console.capture.text();
            assert_eq!(full_console.matches("READY\n").count(), 1);
            assert_eq!(full_console.matches("HANDOVER_COMPLETE\n").count(), 1);
        }

        #[test]
        fn live_sandbox_gpu_handover_no_gpu_passthrough_commits_cleanly() {
            let console = ConsoleGuard::install();
            let tmp = TempDir::new("live-sb-nogpu");
            let store: Arc<dyn BlobStore> = Arc::new(
                LocalDirStore::open(tmp.path().join("blobs")).expect("open LocalDirStore"),
            );

            let job_id = JobId::new(1, 9103);
            let backend = PlatformBackend::host_default();

            let mut blue_sb = RunningSandbox::launch_on_backend(
                backend,
                cold_boot(build_handover_guest_elf(400)),
            )
            .expect("launch Blue sandbox");
            assert!(
                console.capture.wait_for("READY\n", Duration::from_secs(10)),
                "Blue guest did not emit READY; console={:?}",
                console.capture.text()
            );

            let (mut blue_tx, mut green_rx) =
                UnixSocketHandoverTransport::pair().expect("UnixSocketHandoverTransport::pair");
            let green_store = Arc::clone(&store);
            let green_handle = thread::spawn(move || {
                let mut green_fence = LeaseFence::new(PlacementEpoch(22));
                handover_live_sandbox_green_with_gpu::<NoopTransport>(
                    &green_store,
                    &mut green_rx,
                    &mut green_fence,
                    &CrashInjector::none(),
                    GreenGpuLiveHandoverConfig {
                        base: GreenLiveHandoverConfig {
                            green_build_id: 2,
                            backend,
                            restore_options: RestoreOptions::resume(2),
                        },
                        data: GreenDataHandoverConfig {
                            fs_config: SandboxFsConfig::default(),
                            guardian: None,
                            now_wall_ms: None,
                        },
                        gpu: None,
                    },
                )
            });

            let snapshotter = blue_sb.live_snapshotter();
            let mut blue_fence = LeaseFence::new(PlacementEpoch(22));
            let blue_res = handover_live_sandbox_blue_with_gpu::<NoopTransport>(
                &snapshotter,
                &store,
                &mut blue_tx,
                &mut blue_fence,
                &CrashInjector::none(),
                BlueGpuLiveHandoverConfig {
                    base: BlueLiveHandoverConfig {
                        build_id: 1,
                        min_compatible_build: 1,
                        schema_epoch: 1,
                        job_id,
                        placement_epoch: PlacementEpoch(22),
                        handover_id: 91_003,
                        capture_options: CaptureOptions::durable_full(job_id, current_host_arch()),
                        table_images: Vec::new(),
                        external_fds: Vec::new(),
                    },
                    data_snapshot: None,
                    broker_socket_path: Vec::new(),
                    quiesce_timeout: Duration::from_secs(5),
                },
                None,
            )
            .expect("handover_live_sandbox_blue_with_gpu no-gpu");

            let mut green_res = green_handle.join().expect("green thread");

            assert!(blue_res.outcome.error.is_none());
            assert!(blue_res.outcome.commit_sent && blue_res.outcome.ack_received);
            assert!(!blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.rolled_back);

            assert!(green_res.handover.outcome.error.is_none());
            assert!(
                green_res.handover.outcome.guest_owned_by_green
                    && green_res.handover.outcome.resumed
                    && green_res.handover.outcome.ack_sent
            );
            assert!(!green_res.aborted);
            assert!(green_res.gpu_committed.is_none());

            let blue_comp = blue_sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("Blue exits after SIGKILL");
            assert_eq!(blue_comp.live_frames_after_teardown, 0);
            assert_ne!(blue_comp.result, Ok(TaskExit::GroupExited(0)));

            let (mut green_sb, restore_info) =
                green_res.handover.sandbox.take().expect("Green sandbox");
            assert_eq!(restore_info.effective_job_id, job_id);
            let green_comp = green_sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("Green guest exits");
            assert_eq!(
                green_comp.result,
                Ok(TaskExit::GroupExited(0)),
                "Green guest failed; console={:?}",
                console.capture.text()
            );
            assert_eq!(green_comp.live_frames_after_teardown, 0);

            let full_console = console.capture.text();
            assert_eq!(full_console.matches("READY\n").count(), 1);
            assert_eq!(full_console.matches("HANDOVER_COMPLETE\n").count(), 1);
        }

        #[cfg(target_arch = "x86_64")]
        fn build_handover_guest_elf_opening_nvidiactl(sleep_ms: u64) -> Vec<u8> {
            use rvisor_kernel_abi::elf::EM_X86_64;

            const BASE_VADDR: u64 = 0x0040_0000;
            const CODE_OFFSET: usize = 0x1000;

            let mut code: Vec<u8> = Vec::new();
            let mut rodata: Vec<u8> = Vec::new();
            let mut rodata_patches: Vec<(usize, usize)> = Vec::new();
            let mut branch_patches: Vec<(usize, usize)> = Vec::new();
            let mut labels: Vec<Option<usize>> = Vec::new();

            let new_label = |labels: &mut Vec<Option<usize>>| {
                let id = labels.len();
                labels.push(None);
                id
            };
            let add_rodata = |rodata: &mut Vec<u8>, bytes: &[u8]| {
                let off = rodata.len();
                rodata.extend_from_slice(bytes);
                off
            };
            let mov_r64_imm64 = |code: &mut Vec<u8>, reg: u8, imm: u64| {
                let rex = if reg >= 8 { 0x49 } else { 0x48 };
                code.extend_from_slice(&[rex, 0xB8 + (reg & 7)]);
                code.extend_from_slice(&imm.to_le_bytes());
            };
            let write_stdout = |code: &mut Vec<u8>,
                                rodata: &mut Vec<u8>,
                                rodata_patches: &mut Vec<(usize, usize)>,
                                msg: &[u8]| {
                let off = add_rodata(rodata, msg);
                mov_r64_imm64(code, 0, 1); // rax = SYS_write
                mov_r64_imm64(code, 7, 1); // rdi = fd 1
                code.extend_from_slice(&[0x48, 0x8D, 0x35]); // lea rsi, [rip + disp32]
                rodata_patches.push((code.len(), off));
                code.extend_from_slice(&[0, 0, 0, 0]);
                mov_r64_imm64(code, 2, msg.len() as u64); // rdx = len
                code.extend_from_slice(&[0x0F, 0x05]); // syscall
            };
            let exit_group = |code: &mut Vec<u8>, status: u64| {
                mov_r64_imm64(code, 0, 231); // rax = SYS_exit_group
                mov_r64_imm64(code, 7, status); // rdi = status
                code.extend_from_slice(&[0x0F, 0x05]); // syscall
                code.extend_from_slice(&[0x0F, 0x0B]); // ud2
            };

            let fail_label = new_label(&mut labels);

            mov_r64_imm64(&mut code, 3, CANARY_A);
            mov_r64_imm64(&mut code, 14, CANARY_B);
            code.extend_from_slice(&[0x41, 0x56]); // push r14

            // openat(AT_FDCWD, "/dev/nvidiactl", O_RDWR, 0) and keep fd open across handover.
            let dev_off = add_rodata(&mut rodata, b"/dev/nvidiactl\0");
            mov_r64_imm64(&mut code, 0, 257); // rax = SYS_openat
            mov_r64_imm64(&mut code, 7, (-100i64) as u64); // rdi = AT_FDCWD
            code.extend_from_slice(&[0x48, 0x8D, 0x35]); // lea rsi, [rip + disp32]
            rodata_patches.push((code.len(), dev_off));
            code.extend_from_slice(&[0, 0, 0, 0]);
            mov_r64_imm64(&mut code, 2, 2); // rdx = O_RDWR
            mov_r64_imm64(&mut code, 10, 0); // r10 = 0
            code.extend_from_slice(&[0x0F, 0x05]); // syscall
            code.extend_from_slice(&[0x48, 0x83, 0xF8, 0x00]); // cmp rax, 0
            code.extend_from_slice(&[0x0F, 0x8C]); // jl rel32
            branch_patches.push((code.len(), fail_label));
            code.extend_from_slice(&[0, 0, 0, 0]);

            write_stdout(&mut code, &mut rodata, &mut rodata_patches, b"READY\n");

            let tv_sec = sleep_ms / 1000;
            let tv_nsec = (sleep_ms % 1000) * 1_000_000;
            mov_r64_imm64(&mut code, 0, tv_nsec);
            code.push(0x50); // push rax
            mov_r64_imm64(&mut code, 0, tv_sec);
            code.push(0x50); // push rax
            code.extend_from_slice(&[0x48, 0x89, 0xE7]); // mov rdi, rsp
            code.extend_from_slice(&[0x31, 0xF6]); // xor esi, esi
            mov_r64_imm64(&mut code, 0, 35); // rax = SYS_nanosleep
            code.extend_from_slice(&[0x0F, 0x05]); // syscall
            code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x10]); // add rsp, 16

            mov_r64_imm64(&mut code, 0, CANARY_A);
            code.extend_from_slice(&[0x48, 0x39, 0xC3]); // cmp rbx, rax
            code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
            branch_patches.push((code.len(), fail_label));
            code.extend_from_slice(&[0, 0, 0, 0]);

            mov_r64_imm64(&mut code, 0, CANARY_B);
            code.extend_from_slice(&[0x49, 0x39, 0xC6]); // cmp r14, rax
            code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
            branch_patches.push((code.len(), fail_label));
            code.extend_from_slice(&[0, 0, 0, 0]);

            code.push(0x59); // pop rcx
            code.extend_from_slice(&[0x48, 0x39, 0xC1]); // cmp rcx, rax
            code.extend_from_slice(&[0x0F, 0x85]); // jne rel32
            branch_patches.push((code.len(), fail_label));
            code.extend_from_slice(&[0, 0, 0, 0]);

            write_stdout(
                &mut code,
                &mut rodata,
                &mut rodata_patches,
                b"HANDOVER_COMPLETE\n",
            );
            exit_group(&mut code, 0);

            labels[fail_label] = Some(code.len());
            exit_group(&mut code, 42);

            while !code.len().is_multiple_of(16) {
                code.push(0x90);
            }
            let rodata_offset = code.len();
            for (patch_at, data_off) in rodata_patches {
                let target = (rodata_offset + data_off) as i64;
                let rip_after = (patch_at + 4) as i64;
                let rel = (target - rip_after) as i32;
                code[patch_at..patch_at + 4].copy_from_slice(&rel.to_le_bytes());
            }
            for (patch_at, label_id) in branch_patches {
                let target = labels[label_id].expect("bound label") as i64;
                let rip_after = (patch_at + 4) as i64;
                let rel = (target - rip_after) as i32;
                code[patch_at..patch_at + 4].copy_from_slice(&rel.to_le_bytes());
            }

            let payload_len = code.len() + rodata.len();
            let total_size = CODE_OFFSET + payload_len;
            let mut elf = vec![0u8; total_size];
            let mut e_ident = [0u8; 16];
            e_ident[0..4].copy_from_slice(&ELF_MAGIC);
            e_ident[4] = ELFCLASS64;
            e_ident[5] = ELFDATA2LSB;
            e_ident[6] = EV_CURRENT;

            let ehdr = Elf64Ehdr {
                e_ident,
                e_type: ET_EXEC,
                e_machine: EM_X86_64,
                e_version: u32::from(EV_CURRENT),
                e_entry: BASE_VADDR + CODE_OFFSET as u64,
                e_phoff: ELF64_EHDR_SIZE as u64,
                e_shoff: 0,
                e_flags: 0,
                e_ehsize: ELF64_EHDR_SIZE as u16,
                e_phentsize: ELF64_PHDR_SIZE as u16,
                e_phnum: 1,
                e_shentsize: 0,
                e_shnum: 0,
                e_shstrndx: 0,
            };
            let phdr = Elf64Phdr {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: BASE_VADDR,
                p_paddr: BASE_VADDR,
                p_filesz: total_size as u64,
                p_memsz: total_size as u64,
                p_align: 4096,
            };
            elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
            elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE]
                .copy_from_slice(&phdr.to_bytes());
            elf[CODE_OFFSET..CODE_OFFSET + code.len()].copy_from_slice(&code);
            elf[CODE_OFFSET + code.len()..].copy_from_slice(&rodata);
            elf
        }

        #[cfg(target_arch = "aarch64")]
        fn build_handover_guest_elf_opening_nvidiactl(sleep_ms: u64) -> Vec<u8> {
            use rvisor_kernel_abi::elf::EM_AARCH64;

            const BASE_VADDR: u64 = 0x0040_0000;
            const CODE_OFFSET: usize = 0x1000;

            let mut code: Vec<u32> = Vec::new();
            let mut data: Vec<u8> = Vec::new();
            let mut adr_fixups: Vec<(usize, usize)> = Vec::new();
            let mut branch_fixups: Vec<(usize, usize)> = Vec::new();
            let mut labels: Vec<Option<usize>> = Vec::new();

            let movz = |code: &mut Vec<u32>, rd: u32, imm16: u16, shift: u32| {
                code.push(0xD280_0000 | (shift << 21) | (u32::from(imm16) << 5) | rd);
            };
            let movk = |code: &mut Vec<u32>, rd: u32, imm16: u16, shift: u32| {
                code.push(0xF280_0000 | (shift << 21) | (u32::from(imm16) << 5) | rd);
            };
            let mov_imm64 = |code: &mut Vec<u32>, rd: u32, val: u64| {
                movz(code, rd, (val & 0xFFFF) as u16, 0);
                movk(code, rd, ((val >> 16) & 0xFFFF) as u16, 1);
                movk(code, rd, ((val >> 32) & 0xFFFF) as u16, 2);
                movk(code, rd, ((val >> 48) & 0xFFFF) as u16, 3);
            };
            let svc = |code: &mut Vec<u32>, nr: u16| {
                movz(code, 8, nr, 0);
                code.push(0xD400_0001);
            };
            let write_stdout = |code: &mut Vec<u32>,
                                data: &mut Vec<u8>,
                                adr_fixups: &mut Vec<(usize, usize)>,
                                msg: &[u8]| {
                let off = data.len();
                data.extend_from_slice(msg);
                movz(code, 0, 1, 0);
                adr_fixups.push((code.len(), off));
                code.push(0x1000_0001); // adr x1, msg
                movz(code, 2, msg.len() as u16, 0);
                svc(code, 64); // write
            };

            let fail_label = labels.len();
            labels.push(None);

            mov_imm64(&mut code, 19, CANARY_A);
            mov_imm64(&mut code, 20, CANARY_B);
            code.push(0xD100_43FF); // sub sp, sp, #16
            code.push(0xF900_03F4); // str x20, [sp]

            // openat(AT_FDCWD, "/dev/nvidiactl", O_RDWR, 0) and keep fd open.
            let dev_off = data.len();
            data.extend_from_slice(b"/dev/nvidiactl\0");
            code.push(0x9280_0C60); // movn x0, #99 (x0 = -100 = AT_FDCWD)
            adr_fixups.push((code.len(), dev_off));
            code.push(0x1000_0001); // adr x1, "/dev/nvidiactl\0"
            movz(&mut code, 2, 2, 0); // x2 = O_RDWR
            movz(&mut code, 3, 0, 0); // x3 = 0
            svc(&mut code, 56); // openat
            code.push(0xF100_001F); // cmp x0, #0
            branch_fixups.push((code.len(), fail_label));
            code.push(0x5400_000B); // b.lt fail_label

            write_stdout(&mut code, &mut data, &mut adr_fixups, b"READY\n");

            let tv_sec = sleep_ms / 1000;
            let tv_nsec = (sleep_ms % 1000) * 1_000_000;
            code.push(0xD100_43FF); // sub sp, sp, #16
            mov_imm64(&mut code, 9, tv_sec);
            mov_imm64(&mut code, 10, tv_nsec);
            code.push(0xF900_03E9); // str x9, [sp]
            code.push(0xF900_07EA); // str x10, [sp, #8]
            code.push(0x9100_03E0); // mov x0, sp
            movz(&mut code, 1, 0, 0); // x1 = NULL
            svc(&mut code, 101); // nanosleep
            code.push(0x9100_43FF); // add sp, sp, #16

            mov_imm64(&mut code, 9, CANARY_A);
            code.push(0xEB00_001F | (9 << 16) | (19 << 5)); // cmp x19, x9
            branch_fixups.push((code.len(), fail_label));
            code.push(0x5400_0001); // b.ne

            mov_imm64(&mut code, 9, CANARY_B);
            code.push(0xEB00_001F | (9 << 16) | (20 << 5)); // cmp x20, x9
            branch_fixups.push((code.len(), fail_label));
            code.push(0x5400_0001); // b.ne

            code.push(0xF940_03EB); // ldr x11, [sp]
            code.push(0xEB00_001F | (9 << 16) | (11 << 5)); // cmp x11, x9
            branch_fixups.push((code.len(), fail_label));
            code.push(0x5400_0001); // b.ne

            write_stdout(
                &mut code,
                &mut data,
                &mut adr_fixups,
                b"HANDOVER_COMPLETE\n",
            );
            movz(&mut code, 0, 0, 0);
            svc(&mut code, 94); // exit_group(0)

            labels[fail_label] = Some(code.len());
            movz(&mut code, 0, 42, 0);
            svc(&mut code, 94); // exit_group(42)

            let data_start = code.len() * 4;
            for &(at, off) in &adr_fixups {
                let imm = (data_start + off - at * 4) as u32;
                code[at] |= ((imm & 3) << 29) | (((imm >> 2) & 0x7_FFFF) << 5);
            }
            for &(at, lbl) in &branch_fixups {
                let target = labels[lbl].expect("bound label") as i64;
                let imm19 = (target - at as i64) as u32 & 0x7_FFFF;
                code[at] |= imm19 << 5;
            }

            let total = CODE_OFFSET + data_start + data.len();
            let mut elf = vec![0u8; total];
            let mut e_ident = [0u8; 16];
            e_ident[0..4].copy_from_slice(&ELF_MAGIC);
            e_ident[4] = ELFCLASS64;
            e_ident[5] = ELFDATA2LSB;
            e_ident[6] = EV_CURRENT;

            let ehdr = Elf64Ehdr {
                e_ident,
                e_type: ET_EXEC,
                e_machine: EM_AARCH64,
                e_version: u32::from(EV_CURRENT),
                e_entry: BASE_VADDR + CODE_OFFSET as u64,
                e_phoff: ELF64_EHDR_SIZE as u64,
                e_shoff: 0,
                e_flags: 0,
                e_ehsize: ELF64_EHDR_SIZE as u16,
                e_phentsize: ELF64_PHDR_SIZE as u16,
                e_phnum: 1,
                e_shentsize: 0,
                e_shnum: 0,
                e_shstrndx: 0,
            };
            let phdr = Elf64Phdr {
                p_type: PT_LOAD,
                p_flags: PF_R | PF_X,
                p_offset: 0,
                p_vaddr: BASE_VADDR,
                p_paddr: BASE_VADDR,
                p_filesz: total as u64,
                p_memsz: total as u64,
                p_align: 4096,
            };
            elf[0..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
            elf[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE]
                .copy_from_slice(&phdr.to_bytes());
            for (i, insn) in code.iter().enumerate() {
                let at = CODE_OFFSET + i * 4;
                elf[at..at + 4].copy_from_slice(&insn.to_le_bytes());
            }
            elf[CODE_OFFSET + data_start..].copy_from_slice(&data);
            elf
        }

        #[test]
        fn live_sandbox_blue_to_green_handover_with_attached_gpu_and_open_fd() {
            use rvisor_warden_gpu::sandbox::{SandboxDevices, SandboxGpus};

            let console = ConsoleGuard::install();
            let tmp = TempDir::new("live-sb-attached-gpu-fd");
            let broker = InProcessBroker::start(&tmp);
            let store: Arc<dyn BlobStore> = Arc::new(
                LocalDirStore::open(tmp.path().join("blobs")).expect("open LocalDirStore"),
            );

            let job_id = JobId::new(1, 9104);
            let backend = PlatformBackend::host_default();
            let sandbox_gpus = SandboxGpus {
                broker: broker.socket_path.clone(),
                devices: SandboxDevices::Nvidia {
                    driver: DRIVER_VERSION.into(),
                    dev_dir: broker.dev_dir.to_str().unwrap().into(),
                    driver_layer: None,
                    gpus: vec![host_gpu_config()],
                },
            };

            let mut blue_sb = RunningSandbox::launch_with_fs(
                backend,
                cold_boot(build_handover_guest_elf_opening_nvidiactl(400)),
                SandboxFsConfig {
                    gpus: Some(sandbox_gpus),
                    ..SandboxFsConfig::default()
                },
            )
            .expect("launch Blue sandbox with attached GPU");
            assert!(
                console.capture.wait_for("READY\n", Duration::from_secs(10)),
                "Blue guest did not emit READY; console={:?}",
                console.capture.text()
            );

            let blue_dev = blue_sb
                .installed_gpus_weak()
                .expect("installed_gpus")
                .upgrade()
                .expect("live installed_gpus")
                .nvidia_device_file()
                .expect("nvidia_device_file")
                .clone();
            let expected_open_lease_fds = blue_dev.open_lease_fds();
            assert_eq!(
                expected_open_lease_fds.len(),
                1,
                "Blue guest must hold /dev/nvidiactl open in its own VFS"
            );

            // Regular live snapshot MUST refuse the open /dev/nvidiactl FD.
            let snap_err = blue_sb
                .snapshot_live(
                    &store,
                    CaptureOptions::durable_full(job_id, current_host_arch()),
                )
                .expect_err("snapshot_live must refuse open /dev/nvidiactl FD");
            let snap_msg = snap_err.to_string();
            assert!(
                snap_msg.contains("refused") || snap_msg.contains("unsupported"),
                "unexpected snapshot_live error: {snap_msg}"
            );

            // Zero-checkpoint blue-green handover MUST succeed with the same open FD.
            let (mut blue_tx, mut green_rx) =
                UnixSocketHandoverTransport::pair().expect("UnixSocketHandoverTransport::pair");
            let green_store = Arc::clone(&store);
            let green_reg = Arc::new(BackingRegistry::new());
            let green_reg_for_thread = Arc::clone(&green_reg);
            let expected_fds_for_hook = expected_open_lease_fds.clone();

            let green_handle = thread::spawn(move || {
                let green_vfs = host_vfs();
                let mut green_fence = LeaseFence::new(PlacementEpoch(23));
                let res = handover_live_sandbox_green_with_gpu(
                    &green_store,
                    &mut green_rx,
                    &mut green_fence,
                    &CrashInjector::none(),
                    GreenGpuLiveHandoverConfig {
                        base: GreenLiveHandoverConfig {
                            green_build_id: 11,
                            backend,
                            restore_options: RestoreOptions::resume(2),
                        },
                        data: GreenDataHandoverConfig {
                            fs_config: SandboxFsConfig::default(),
                            guardian: None,
                            now_wall_ms: None,
                        },
                        gpu: Some(GreenGpuHandoverConfig {
                            green_build_id: 11,
                            vfs: &green_vfs.vfs,
                            thread: &green_vfs.thread,
                            dev_fs: Some(&green_vfs.dev),
                            backing_registry: Some(Arc::clone(&green_reg_for_thread)),
                            device_registry: Some(Arc::new(BackingDeviceRegistry(Arc::clone(
                                &green_reg_for_thread,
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
                                assert_eq!(dev.proxy().passthrough().role(), BrokerRole::Standby);
                                assert_eq!(dev.open_lease_fds(), expected_fds_for_hook);
                                Ok(())
                            })),
                        }),
                    },
                );
                (res, green_vfs)
            });

            let snapshotter = blue_sb.live_snapshotter();
            let socket_bytes = broker.socket_path.as_os_str().as_bytes().to_vec();
            let mut blue_gpu_state = BlueGpuHandoverState::new(Some(blue_dev), None);
            let mut blue_fence = LeaseFence::new(PlacementEpoch(23));
            let blue_res = handover_live_sandbox_blue_with_gpu(
                &snapshotter,
                &store,
                &mut blue_tx,
                &mut blue_fence,
                &CrashInjector::none(),
                BlueGpuLiveHandoverConfig {
                    base: BlueLiveHandoverConfig {
                        build_id: 10,
                        min_compatible_build: 10,
                        schema_epoch: 1,
                        job_id,
                        placement_epoch: PlacementEpoch(23),
                        handover_id: 91_004,
                        capture_options: CaptureOptions::durable_full(job_id, current_host_arch()),
                        table_images: Vec::new(),
                        external_fds: Vec::new(),
                    },
                    data_snapshot: None,
                    broker_socket_path: socket_bytes,
                    quiesce_timeout: Duration::from_secs(5),
                },
                Some(&mut blue_gpu_state),
            )
            .expect("handover_live_sandbox_blue_with_gpu with open GPU FD");

            let (mut green_res, _green_vfs) = green_handle.join().expect("green thread");

            assert!(blue_res.outcome.error.is_none());
            assert!(blue_res.outcome.commit_sent && blue_res.outcome.ack_received);
            assert!(!blue_res.outcome.guest_owned_by_blue && !blue_res.outcome.rolled_back);
            assert!(blue_gpu_state.retired && !blue_gpu_state.quiesced);
            drop(blue_gpu_state);

            let blue_comp = blue_sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("Blue exits after SIGKILL");
            assert_eq!(blue_comp.live_frames_after_teardown, 0);
            assert_ne!(blue_comp.result, Ok(TaskExit::GroupExited(0)));

            assert!(green_res.handover.outcome.error.is_none());
            assert!(
                green_res.handover.outcome.guest_owned_by_green
                    && green_res.handover.outcome.resumed
                    && green_res.handover.outcome.ack_sent
            );
            assert!(!green_res.aborted);

            let (mut green_sb, restore_info) =
                green_res.handover.sandbox.take().expect("Green sandbox");
            assert_eq!(restore_info.effective_job_id, job_id);
            let green_comp = green_sb
                .recv_completion_timeout(Duration::from_secs(10))
                .expect("Green guest exits");
            assert_eq!(
                green_comp.result,
                Ok(TaskExit::GroupExited(0)),
                "Green guest failed; console={:?}",
                console.capture.text()
            );
            assert_eq!(green_comp.live_frames_after_teardown, 0);

            let full_console = console.capture.text();
            assert_eq!(full_console.matches("READY\n").count(), 1);
            assert_eq!(full_console.matches("HANDOVER_COMPLETE\n").count(), 1);

            let committed_gpu = green_res
                .gpu_committed
                .take()
                .expect("committed Green GPU state");
            assert_eq!(committed_gpu.broker_epoch, Some(2));
            let green_dev = committed_gpu.device_file.expect("Green NvidiaDeviceFile");
            let broker_state = green_dev
                .proxy()
                .passthrough()
                .broker()
                .get_state()
                .expect("Green broker get_state");
            assert_eq!(broker_state.epoch, 2);
            assert_eq!(broker_state.your_role, WardenRole::Active);
            assert_eq!(broker_state.fds.len(), 1);
        }
    }
}
