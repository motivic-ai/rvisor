#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! End-to-end live blue-green handover tests for [`NvidiaDeviceFile`].
//!
//! Drives a real `rvisor-warden-gpuio` [`BrokerServer`] (using [`FnExecutor`])
//! and two `rvisor-kernel-fs::Vfs` instances (Warden A and Standby Warden B) to
//! verify:
//! 1. Full live blue-green handover in both `dev = Some(...)` and `dev = None`
//!    modes, proving outgoing Warden A teardown after `mark_handed_over()` sends
//!    zero `close_fd` calls to the broker while Standby Warden B seamlessly
//!    continues serving ioctls on the same `backend_id`s and closes them cleanly
//!    upon release.
//! 2. Aborted handover rollback (`quiesce_and_export_handover` ->
//!    `resume_after_aborted_handover`) restoring full service on Warden A.
//! 3. Regression check that normal teardown without `mark_handed_over()` still
//!    closes every broker descriptor.
//! 4. Devfs rollback when `install_nvidia_devices_from_handover` fails during
//!    `Vfs::try_register_file_ops`.

#[path = "support/sandbox.rs"]
mod sandbox;

use std::fs;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_kernel_fs::{
    CreateInodeSpec, FdTable, FileOpContext, FileOps, Filesystem, GuestMemoryIo, IoctlFileContext,
    MemFs, MmapRequest, MountFlags, OpenFlags, Vfs, makedev,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    Nv0000CtrlGpuGetAttachedIdsParams, Nv0000CtrlGpuGetIdInfoV2Params, Nv0080AllocParameters,
    Nv2080AllocParameters, Nvos00Parameters, Nvos54Parameters, Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{NvHandle, NvP64};
use rvisor_warden_gpu::broker_transport::{GpuioBrokerTransport, NESTED_ARENA_ALIGN};
use rvisor_warden_gpu::chardev::{
    DeviceRegistry, NVIDIA_CTL_MINOR, NVIDIA_FILE_KIND, NVIDIA_MAJOR, NVIDIA_UVM_MAJOR,
    NvidiaChardevHandoverState, NvidiaDeviceFile, install_nvidia_devices,
    install_nvidia_devices_from_handover, install_nvidia_devices_mappable,
};
use rvisor_warden_gpu::nvidia::{
    GpuUuid, HostGpuConfig, NV01_ROOT_CLIENT, NvidiaProxy, VIRTUAL_GPU_ID_BASE,
};
use rvisor_warden_gpu::object_tree::NonCheckpointableReason;
use rvisor_warden_gpu::passthrough::{
    BrokerFdId, BrokerTransport, CapabilityMask, GuestPin, PassthroughError, PollNotifier,
    StagedIoctl, TransientMapId, TransientMapping, VirtualDeviceKind,
};
use rvisor_warden_gpuio::{
    BrokerConfig, BrokerServer, BrokerShutdownHandle, FnExecutor, IoctlExecutor,
};

const DRIVER_VERSION: &str = "580.196.11";
const HOST_GPU_ID: u32 = 0x0000_0300;
const HOST_GPU_MINOR: u32 = 0;
const MEM_BASE: u64 = 0x10_0000;
const A: u64 = MEM_BASE;
const B: u64 = MEM_BASE + 0x1000;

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
            "rvisor-chardev-handover-{tag}-{}-{n}",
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

/// Stand-in NVIDIA RM ioctl executor running inside a real `BrokerServer`.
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
                    p.h_object_new = NvHandle(h);
                }
                p.status = 0;
                block[..Nvos64Parameters::SIZE].copy_from_slice(&p.to_bytes());
                Ok(0)
            }
            c::NV_ESC_RM_CONTROL => {
                if block.len() < Nvos54Parameters::SIZE {
                    return Err(Errno::EINVAL.0);
                }
                let mut p = Nvos54Parameters::from_bytes(block).map_err(|_| Errno::EINVAL.0)?;
                if p.cmd == c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS {
                    let nested_off = Nvos54Parameters::SIZE.next_multiple_of(NESTED_ARENA_ALIGN);
                    let nested_end = nested_off + Nv0000CtrlGpuGetAttachedIdsParams::SIZE;
                    if block.len() < nested_end {
                        return Err(Errno::EINVAL.0);
                    }
                    let mut ids = [0xFFFF_FFFFu32; 32];
                    ids[0] = HOST_GPU_ID;
                    let params = Nv0000CtrlGpuGetAttachedIdsParams { gpu_ids: ids };
                    block[nested_off..nested_end].copy_from_slice(&params.to_bytes());
                } else if p.cmd == c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2 {
                    let nested_off = Nvos54Parameters::SIZE.next_multiple_of(NESTED_ARENA_ALIGN);
                    let nested_end = nested_off + Nv0000CtrlGpuGetIdInfoV2Params::SIZE;
                    if block.len() < nested_end {
                        return Err(Errno::EINVAL.0);
                    }
                    let mut info =
                        Nv0000CtrlGpuGetIdInfoV2Params::from_bytes(&block[nested_off..nested_end])
                            .map_err(|_| Errno::EINVAL.0)?;
                    info.device_instance = 0;
                    info.sub_device_instance = 0;
                    block[nested_off..nested_end].copy_from_slice(&info.to_bytes());
                }
                p.status = 0;
                block[..Nvos54Parameters::SIZE].copy_from_slice(&p.to_bytes());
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

/// Counting wrapper around [`GpuioBrokerTransport`] so tests can assert exact
/// `close_fd` call counts in addition to querying live broker state.
///
/// Opens pollable local socket-pair endpoints imported into the real broker so
/// `epoll_ctl(EPOLL_CTL_ADD)` (`arm_poll`) succeeds without real `/dev/nvidia*`.
struct CountingGpuioTransport {
    inner: GpuioBrokerTransport,
    close_calls: Arc<AtomicUsize>,
    _peers: Mutex<Vec<UnixStream>>,
}

impl CountingGpuioTransport {
    fn new(inner: GpuioBrokerTransport) -> (Self, Arc<AtomicUsize>) {
        let close_calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                inner,
                close_calls: Arc::clone(&close_calls),
                _peers: Mutex::new(Vec::new()),
            },
            close_calls,
        )
    }

    fn inner(&self) -> &GpuioBrokerTransport {
        &self.inner
    }
}

impl BrokerTransport for CountingGpuioTransport {
    fn open_device(&self, _host_path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let (peer, dev) = UnixStream::pair().map_err(|e| PassthroughError::BrokerErrno {
            op: "socket_pair",
            errno: e.raw_os_error().unwrap_or(5),
        })?;
        let bfd = self.inner.import_borrowed_fd(dev.as_fd())?;
        self._peers.lock().unwrap().push(peer);
        Ok(bfd)
    }
    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.close_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.close_fd(fd)
    }
    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        self.inner.ioctl(fd, request, arena_offset, param_buf)
    }
    fn ioctl_staged(
        &self,
        fd: BrokerFdId,
        request: u64,
        staged: &mut StagedIoctl,
    ) -> Result<i32, PassthroughError> {
        self.inner.ioctl_staged(fd, request, staged)
    }
    fn import_fd(&self, local_fd_token: u32) -> Result<BrokerFdId, PassthroughError> {
        self.inner.import_fd(local_fd_token)
    }
    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.inner.export_fd(fd)
    }
    fn export_device_fd(&self, fd: BrokerFdId) -> Result<OwnedFd, PassthroughError> {
        self.inner.export_device_fd(fd)
    }
    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        self.inner.map_transient(extent, prot)
    }
    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.inner.unmap_transient(id)
    }
    fn arm_poll(&self, fd: BrokerFdId, events: u32) -> Result<(), PassthroughError> {
        self.inner.arm_poll(fd, events)
    }
    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        self.inner.take_poll_latch(fd)
    }
    fn poll_notifier(&self) -> Result<Option<Box<dyn PollNotifier>>, PassthroughError> {
        self.inner.poll_notifier()
    }
    fn arena_base(&self) -> u64 {
        self.inner.arena_base()
    }
    fn arena_capacity(&self) -> usize {
        self.inner.arena_capacity()
    }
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
        model_name: "RTX-Handover-Test".into(),
        driver_version: DRIVER_VERSION.into(),
        uuid: GpuUuid([0xAA; 16]),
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

fn vfs_alloc_root_client(env: &mut HostVfs, ctl_fd: u32, mem: &HostMemory) -> u32 {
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
    mem.write(A, &p.to_bytes());
    let req = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);
    let ret = env
        .vfs
        .ioctl_with_memory(&mut env.thread, &env.fds, ctl_fd, req, A, mem)
        .unwrap();
    assert_eq!(ret, 0);
    let reply = Nvos64Parameters::from_bytes(&mem.read(A, Nvos64Parameters::SIZE)).unwrap();
    assert_eq!(reply.status, 0);
    reply.h_object_new.0
}

fn vfs_alloc_device_and_subdevice(env: &mut HostVfs, ctl_fd: u32, client: u32, mem: &HostMemory) {
    // Query GET_ID_INFO_V2 first so NvidiaProxy populates `device_instances`.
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
    mem.write(B, &id_v2.to_bytes());
    let ctrl_id = Nvos54Parameters {
        h_client: NvHandle(client),
        h_object: NvHandle(client),
        cmd: c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
        flags: 0,
        params: NvP64(B),
        params_size: Nv0000CtrlGpuGetIdInfoV2Params::SIZE as u32,
        status: 0,
    };
    mem.write(A, &ctrl_id.to_bytes());
    let ctrl_req = nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, ctl_fd, ctrl_req, A, mem)
            .unwrap(),
        0
    );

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
    mem.write(B, &dev_params.to_bytes());
    let dev_alloc = Nvos64Parameters {
        h_root: NvHandle(client),
        h_object_parent: NvHandle(client),
        h_object_new: NvHandle(0xD001),
        h_class: c::NV01_DEVICE_0.raw(),
        p_alloc_parms: NvP64(B),
        p_rights_requested: NvP64(0),
        params_size: Nv0080AllocParameters::SIZE as u32,
        flags: 0,
        status: 0,
    };
    mem.write(A, &dev_alloc.to_bytes());
    let req = nv_iowr(c::NV_ESC_RM_ALLOC, Nvos64Parameters::SIZE);
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, ctl_fd, req, A, mem)
            .unwrap(),
        0
    );

    let sub_params = Nv2080AllocParameters { sub_device_id: 0 };
    mem.write(B, &sub_params.to_bytes());
    let sub_alloc = Nvos64Parameters {
        h_root: NvHandle(client),
        h_object_parent: NvHandle(0xD001),
        h_object_new: NvHandle(0x5001),
        h_class: c::NV20_SUBDEVICE_0.raw(),
        p_alloc_parms: NvP64(B),
        p_rights_requested: NvP64(0),
        params_size: Nv2080AllocParameters::SIZE as u32,
        flags: 0,
        status: 0,
    };
    mem.write(A, &sub_alloc.to_bytes());
    assert_eq!(
        env.vfs
            .ioctl_with_memory(&mut env.thread, &env.fds, ctl_fd, req, A, mem)
            .unwrap(),
        0
    );
}

fn file_ops_get_attached_ids<B: BrokerTransport + 'static>(
    file: &NvidiaDeviceFile<B>,
    backend_id: u64,
    client: u32,
    mem: &HostMemory,
) -> Nv0000CtrlGpuGetAttachedIdsParams {
    let inner = Nv0000CtrlGpuGetAttachedIdsParams { gpu_ids: [0; 32] };
    mem.write(B, &inner.to_bytes());
    let ctrl = Nvos54Parameters {
        h_client: NvHandle(client),
        h_object: NvHandle(client),
        cmd: c::NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        flags: 0,
        params: NvP64(B),
        params_size: Nv0000CtrlGpuGetAttachedIdsParams::SIZE as u32,
        status: 0,
    };
    mem.write(A, &ctrl.to_bytes());
    let req = nv_iowr(c::NV_ESC_RM_CONTROL, Nvos54Parameters::SIZE);
    let ctx = synthetic_ioctl_ctx(backend_id, u64::MAX);
    assert_eq!(file.ioctl_with_memory(&ctx, req, A, mem).unwrap(), 0);
    let reply = Nvos54Parameters::from_bytes(&mem.read(A, Nvos54Parameters::SIZE)).unwrap();
    assert_eq!(reply.status, 0);
    Nv0000CtrlGpuGetAttachedIdsParams::from_bytes(
        &mem.read(B, Nv0000CtrlGpuGetAttachedIdsParams::SIZE),
    )
    .unwrap()
}

fn run_live_handover_scenario(create_dev_nodes_on_b: bool) {
    let tag = if create_dev_nodes_on_b {
        "dev-some"
    } else {
        "dev-none"
    };
    let dir = TempDir::new(tag);
    let broker = InProcessBroker::start(&dir);

    // --- Warden A setup ---
    let mut env_a = host_vfs();
    let t_a_raw = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
    let (t_a, close_calls_a) = CountingGpuioTransport::new(t_a_raw);
    let proxy_a = Arc::new(
        NvidiaProxy::with_driver_version_str(
            t_a,
            vec![host_gpu_config()],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        )
        .unwrap()
        .with_dev_dir(broker.dev_dir.to_str().unwrap()),
    );
    let file_a = install_nvidia_devices(&env_a.vfs, &env_a.thread, &env_a.dev, proxy_a).unwrap();

    // Open /dev/nvidiactl, /dev/nvidia0, /dev/nvidia-uvm through Vfs -> FileOps::on_open.
    let ctl_fd = env_a
        .vfs
        .open(
            &env_a.thread,
            env_a.fs_ctx,
            &env_a.fds,
            b"/dev/nvidiactl",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let _gpu_fd = env_a
        .vfs
        .open(
            &env_a.thread,
            env_a.fs_ctx,
            &env_a.fds,
            b"/dev/nvidia0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let _uvm_fd = env_a
        .vfs
        .open(
            &env_a.thread,
            env_a.fs_ctx,
            &env_a.fds,
            b"/dev/nvidia-uvm",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    let lease_fds_a = file_a.open_lease_fds();
    assert_eq!(
        lease_fds_a.len(),
        3,
        "expected 3 open lease fds on Warden A"
    );
    let ctl_backend_id = u64::from(lease_fds_a[0]);

    // Allocate RM client + device + subdevice through Vfs -> FileOps::ioctl_with_memory.
    let mem = HostMemory::new();
    let client = vfs_alloc_root_client(&mut env_a, ctl_fd, &mem);
    vfs_alloc_device_and_subdevice(&mut env_a, ctl_fd, client, &mem);

    // --- Export & encode on Warden A ---
    let exported = file_a
        .quiesce_and_export_handover(Duration::from_secs(2))
        .unwrap();
    assert_eq!(exported.open_lease_fds, lease_fds_a);
    let wire = exported.encode().unwrap();
    let decoded = NvidiaChardevHandoverState::decode(&wire).unwrap();
    assert_eq!(decoded, exported);

    // --- Standby Warden B setup ---
    let env_b = host_vfs();
    if !create_dev_nodes_on_b {
        // Simulate a restored Vfs that already has the devfs character-device inodes.
        let ctl_spec = CreateInodeSpec::char_dev(
            0o666,
            makedev(NVIDIA_MAJOR, NVIDIA_CTL_MINOR),
            NVIDIA_FILE_KIND,
            u64::MAX,
        );
        env_b
            .dev
            .create_entry(
                &env_b.thread,
                env_b.dev.root_dentry(),
                b"nvidiactl",
                &ctl_spec,
                false,
            )
            .unwrap();
        let uvm_spec = CreateInodeSpec::char_dev(
            0o666,
            makedev(NVIDIA_UVM_MAJOR, 0),
            NVIDIA_FILE_KIND,
            u64::MAX - 1,
        );
        env_b
            .dev
            .create_entry(
                &env_b.thread,
                env_b.dev.root_dentry(),
                b"nvidia-uvm",
                &uvm_spec,
                false,
            )
            .unwrap();
        let gpu0_spec =
            CreateInodeSpec::char_dev(0o666, makedev(NVIDIA_MAJOR, 0), NVIDIA_FILE_KIND, 0);
        env_b
            .dev
            .create_entry(
                &env_b.thread,
                env_b.dev.root_dentry(),
                b"nvidia0",
                &gpu0_spec,
                false,
            )
            .unwrap();
    }

    let t_b_raw = GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap();
    let (t_b, close_calls_b) = CountingGpuioTransport::new(t_b_raw);
    let dev_arg = create_dev_nodes_on_b.then_some(env_b.dev.as_ref());
    let file_b = install_nvidia_devices_from_handover(
        &env_b.vfs,
        &env_b.thread,
        dev_arg,
        t_b,
        decoded,
        None,
        |pe| Ok(GuestPin::new(pe.extent, pe.address_space, || {})),
    )
    .expect("install_nvidia_devices_from_handover");
    assert_eq!(file_b.open_lease_fds(), lease_fds_a);
    assert!(!file_b.is_handed_over());

    // Commit broker handover + promote Warden B's proxy to Active.
    let epoch = file_b
        .proxy()
        .passthrough()
        .broker()
        .inner()
        .commit_active()
        .unwrap();
    assert_eq!(epoch, 2);
    file_b.commit_active();

    // Mark Warden A handed over and tear down Warden A's NvidiaDeviceFile + Vfs.
    file_a.mark_handed_over();
    assert!(file_a.is_handed_over());
    drop(env_a);
    drop(file_a);

    // Warden A teardown MUST have sent ZERO close_fd calls to the broker!
    assert_eq!(
        close_calls_a.load(Ordering::SeqCst),
        0,
        "handed-over Warden A teardown must never close broker descriptors"
    );
    let state_after_a_drop = file_b
        .proxy()
        .passthrough()
        .broker()
        .inner()
        .get_state()
        .unwrap();
    assert_eq!(
        state_after_a_drop.fds.len(),
        3,
        "all 3 broker descriptors must remain open after Warden A drops"
    );

    // --- Warden B continues serving ioctls on the exact same backend_id ---
    let attached = file_ops_get_attached_ids(&file_b, ctl_backend_id, client, &mem);
    assert_eq!(attached.gpu_ids[0], VIRTUAL_GPU_ID_BASE);
    assert_eq!(attached.gpu_ids[1], 0xFFFF_FFFF);

    // Free subdevice & device on Warden B using Warden A's live handles.
    for (parent, obj) in [(0xD001u32, 0x5001u32), (client, 0xD001u32)] {
        let free_p = Nvos00Parameters {
            h_root: NvHandle(client),
            h_object_parent: NvHandle(parent),
            h_object_old: NvHandle(obj),
            status: 0,
        };
        mem.write(A, &free_p.to_bytes());
        let req = nv_iowr(c::NV_ESC_RM_FREE, Nvos00Parameters::SIZE);
        let ctx = synthetic_ioctl_ctx(ctl_backend_id, u64::MAX);
        assert_eq!(file_b.ioctl_with_memory(&ctx, req, A, &mem).unwrap(), 0);
    }

    // Opening a new file on Warden B's Vfs works in both `dev = Some` and `dev = None` modes.
    let new_fd = env_b
        .vfs
        .open(
            &env_b.thread,
            env_b.fs_ctx,
            &env_b.fds,
            b"/dev/nvidiactl",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    env_b.vfs.close(&env_b.thread, &env_b.fds, new_fd).unwrap();
    assert_eq!(close_calls_b.load(Ordering::SeqCst), 1);

    // Releasing the 3 handed-over descriptors on Warden B MUST close them in the broker.
    let off = AtomicU64::new(0);
    for &gfd in &lease_fds_a {
        let ctx = synthetic_release_ctx(&env_b.thread, &off, u64::from(gfd), u64::MAX);
        file_b.release(&ctx);
    }
    assert!(file_b.open_lease_fds().is_empty());
    assert_eq!(
        close_calls_b.load(Ordering::SeqCst),
        4,
        "Warden B must close all 3 handed-over descriptors plus the 1 new open"
    );
    let final_state = file_b
        .proxy()
        .passthrough()
        .broker()
        .inner()
        .get_state()
        .unwrap();
    assert!(
        final_state.fds.is_empty(),
        "broker must have 0 open fds once Warden B releases all descriptors"
    );
}

#[test]
fn live_blue_green_handover_dev_some_preserves_fds_and_serves_on_b() {
    run_live_handover_scenario(true);
}

#[test]
fn live_blue_green_handover_dev_none_preserves_fds_and_serves_on_b() {
    run_live_handover_scenario(false);
}

#[test]
fn aborted_handover_rollback_resumes_service_on_warden_a() {
    let dir = TempDir::new("abort");
    let broker = InProcessBroker::start(&dir);

    let mut env_a = host_vfs();
    let t_a_raw = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
    let (t_a, _close_calls_a) = CountingGpuioTransport::new(t_a_raw);
    let proxy_a = Arc::new(
        NvidiaProxy::with_driver_version_str(
            t_a,
            vec![host_gpu_config()],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        )
        .unwrap()
        .with_dev_dir(broker.dev_dir.to_str().unwrap()),
    );
    let file_a = install_nvidia_devices(&env_a.vfs, &env_a.thread, &env_a.dev, proxy_a).unwrap();

    let ctl_fd = env_a
        .vfs
        .open(
            &env_a.thread,
            env_a.fs_ctx,
            &env_a.fds,
            b"/dev/nvidiactl",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let mem = HostMemory::new();
    let client = vfs_alloc_root_client(&mut env_a, ctl_fd, &mem);

    // Quiesce & export on Warden A; Warden A is now fenced.
    let _exported = file_a
        .quiesce_and_export_handover(Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        env_a.vfs.open(
            &env_a.thread,
            env_a.fs_ctx,
            &env_a.fds,
            b"/dev/nvidia0",
            OpenFlags::RDWR,
            0,
        ),
        Err(Errno::EIO)
    );

    // Simulate standby failure before commit -> abort & resume Warden A.
    file_a.resume_after_aborted_handover();

    // Warden A resumes normal ioctl and open service on its existing open fds.
    let ctl_backend_id = u64::from(file_a.open_lease_fds()[0]);
    let attached = file_ops_get_attached_ids(&file_a, ctl_backend_id, client, &mem);
    assert_eq!(attached.gpu_ids[0], VIRTUAL_GPU_ID_BASE);

    let gpu_fd = env_a
        .vfs
        .open(
            &env_a.thread,
            env_a.fs_ctx,
            &env_a.fds,
            b"/dev/nvidia0",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(file_a.open_lease_fds().len(), 2);
    env_a.vfs.close(&env_a.thread, &env_a.fds, gpu_fd).unwrap();
    env_a.vfs.close(&env_a.thread, &env_a.fds, ctl_fd).unwrap();
    assert!(file_a.open_lease_fds().is_empty());
}

#[test]
fn non_handed_over_drop_still_closes_broker_fds() {
    let dir = TempDir::new("normal-drop");
    let broker = InProcessBroker::start(&dir);

    let env_a = host_vfs();
    let t_a_raw = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
    let (t_a, close_calls_a) = CountingGpuioTransport::new(t_a_raw);
    let proxy_a = Arc::new(
        NvidiaProxy::with_driver_version_str(
            t_a,
            vec![host_gpu_config()],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        )
        .unwrap()
        .with_dev_dir(broker.dev_dir.to_str().unwrap()),
    );
    let file_a = install_nvidia_devices(&env_a.vfs, &env_a.thread, &env_a.dev, proxy_a).unwrap();

    for path in [
        &b"/dev/nvidiactl"[..],
        &b"/dev/nvidia0"[..],
        &b"/dev/nvidia-uvm"[..],
    ] {
        env_a
            .vfs
            .open(
                &env_a.thread,
                env_a.fs_ctx,
                &env_a.fds,
                path,
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
    }
    assert_eq!(file_a.open_lease_fds().len(), 3);
    assert!(!file_a.is_handed_over());

    // Attach a standby observer just to inspect broker state after Warden A drops without mark_handed_over().
    let observer = GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap();
    assert_eq!(observer.get_state().unwrap().fds.len(), 3);

    // Drop Warden A WITHOUT mark_handed_over(): FdLease::drop MUST close all 3 broker fds.
    drop(env_a);
    drop(file_a);

    assert_eq!(
        close_calls_a.load(Ordering::SeqCst),
        3,
        "normal teardown without mark_handed_over() must close all 3 broker fds"
    );
    assert!(
        observer.get_state().unwrap().fds.is_empty(),
        "broker must have 0 open fds after normal Warden A teardown"
    );
}

#[test]
fn standby_install_rolls_back_dev_nodes_on_duplicate_file_ops_registration() {
    let dir = TempDir::new("rollback");
    let broker = InProcessBroker::start(&dir);

    // Export a valid state from Warden A.
    let env_a = host_vfs();
    let t_a_raw = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
    let (t_a, _close_calls_a) = CountingGpuioTransport::new(t_a_raw);
    let proxy_a = Arc::new(
        NvidiaProxy::with_driver_version_str(
            t_a,
            vec![host_gpu_config()],
            CapabilityMask::DEFAULT_COMPUTE,
            DRIVER_VERSION,
            false,
        )
        .unwrap()
        .with_dev_dir(broker.dev_dir.to_str().unwrap()),
    );
    let file_a = install_nvidia_devices(&env_a.vfs, &env_a.thread, &env_a.dev, proxy_a).unwrap();
    let _ctl = env_a
        .vfs
        .open(
            &env_a.thread,
            env_a.fs_ctx,
            &env_a.fds,
            b"/dev/nvidiactl",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let exported = file_a
        .quiesce_and_export_handover(Duration::from_secs(2))
        .unwrap();

    // Pre-occupy NVIDIA_FILE_KIND on env_b.vfs so try_register_file_ops fails with EEXIST.
    let env_b = host_vfs();
    env_b
        .vfs
        .register_file_ops(NVIDIA_FILE_KIND, Arc::clone(&file_a) as Arc<dyn FileOps>);

    let t_b = GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap();
    let err = install_nvidia_devices_from_handover(
        &env_b.vfs,
        &env_b.thread,
        Some(&env_b.dev),
        t_b,
        exported,
        None,
        |pe| Ok(GuestPin::new(pe.extent, pe.address_space, || {})),
    )
    .err()
    .expect("duplicate NVIDIA_FILE_KIND registration must fail");
    assert!(
        err.contains("NVIDIA_FILE_KIND"),
        "unexpected error message: {err}"
    );

    // Every devfs node created before the failure must have been rolled back!
    for path in [
        &b"/dev/nvidiactl"[..],
        &b"/dev/nvidia-uvm"[..],
        &b"/dev/nvidia0"[..],
    ] {
        assert_eq!(
            env_b.vfs.open(
                &env_b.thread,
                env_b.fs_ctx,
                &env_b.fds,
                path,
                OpenFlags::PATH,
                0
            ),
            Err(Errno::ENOENT),
            "devfs node {} must be rolled back on failed install",
            String::from_utf8_lossy(path)
        );
    }

    // Resume and clean up Warden A.
    file_a.resume_after_aborted_handover();
}

struct NoopRegistry(AtomicU32);

impl DeviceRegistry for NoopRegistry {
    fn register(&self, _fd: OwnedFd) -> Result<u32, Errno> {
        Ok(self.0.fetch_add(1, Ordering::Relaxed))
    }
    fn unregister(&self, _device_id: u32) {}
}

#[test]
fn handover_with_mapped_uvm_descriptor_refuses_checkpoint_until_closed() {
    let uvm_req = |addr: u64, len: u64| MmapRequest {
        addr,
        len,
        prot: PROT_READ | PROT_WRITE,
        flags: MAP_SHARED | MAP_FIXED,
        offset: addr,
        page_size: 4096,
    };

    for (tag, add_managed) in [("uvm-plain", false), ("uvm-managed", true)] {
        let dir = TempDir::new(tag);
        let broker = InProcessBroker::start(&dir);

        let env_a = host_vfs();
        let (t_a, _) = CountingGpuioTransport::new(
            GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap(),
        );
        let proxy_a = Arc::new(
            NvidiaProxy::with_driver_version_str(
                t_a,
                vec![host_gpu_config()],
                CapabilityMask::DEFAULT_COMPUTE,
                DRIVER_VERSION,
                false,
            )
            .unwrap()
            .with_dev_dir(broker.dev_dir.to_str().unwrap()),
        );
        let file_a = install_nvidia_devices_mappable(
            &env_a.vfs,
            &env_a.thread,
            &env_a.dev,
            proxy_a,
            Arc::new(NoopRegistry(AtomicU32::new(1))),
        )
        .unwrap();

        let uvm_fd = env_a
            .vfs
            .open(
                &env_a.thread,
                env_a.fs_ctx,
                &env_a.fds,
                b"/dev/nvidia-uvm",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        let uvm_gfd = file_a
            .proxy()
            .passthrough()
            .open_fds()
            .into_iter()
            .find(|f| f.device_kind == VirtualDeviceKind::NvidiaUvm)
            .unwrap()
            .guest_fd;

        let plain_map = env_a
            .vfs
            .mmap_device(
                &env_a.thread,
                &env_a.fds,
                uvm_fd,
                &uvm_req(0x3000_0000, 2 << 20),
            )
            .unwrap();
        let managed_map = add_managed.then(|| {
            env_a
                .vfs
                .mmap_device(
                    &env_a.thread,
                    &env_a.fds,
                    uvm_fd,
                    &uvm_req(0x3200_0000, 64 << 20),
                )
                .unwrap()
        });
        if add_managed {
            assert_eq!(
                file_a.proxy().check_checkpointable().unwrap_err(),
                vec![NonCheckpointableReason::UvmMappings {
                    guest_fd: uvm_gfd,
                    count: 2,
                    bytes: 66 << 20,
                }]
            );
        } else {
            assert!(file_a.proxy().check_checkpointable().is_ok());
        }

        let wire = file_a
            .quiesce_and_export_handover(Duration::from_secs(2))
            .unwrap()
            .encode()
            .unwrap();
        let decoded = NvidiaChardevHandoverState::decode(&wire).unwrap();

        let env_b = host_vfs();
        let (t_b, _) = CountingGpuioTransport::new(
            GpuioBrokerTransport::attach_standby(&broker.socket_path).unwrap(),
        );
        let file_b = install_nvidia_devices_from_handover(
            &env_b.vfs,
            &env_b.thread,
            Some(&env_b.dev),
            t_b,
            decoded,
            Some(Arc::new(NoopRegistry(AtomicU32::new(1)))),
            |pe| Ok(GuestPin::new(pe.extent, pe.address_space, || {})),
        )
        .unwrap();
        file_b
            .proxy()
            .passthrough()
            .broker()
            .inner()
            .commit_active()
            .unwrap();
        file_b.commit_active();

        file_a.mark_handed_over();
        drop(managed_map);
        drop(plain_map);
        drop(env_a);
        drop(file_a);

        assert_eq!(
            file_b.proxy().check_checkpointable().unwrap_err(),
            vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade { guest_fd: uvm_gfd }]
        );

        let off = AtomicU64::new(0);
        file_b.release(&synthetic_release_ctx(
            &env_b.thread,
            &off,
            u64::from(uvm_gfd.0),
            u64::MAX - 1,
        ));
        assert!(file_b.proxy().check_checkpointable().is_ok());
    }
}
