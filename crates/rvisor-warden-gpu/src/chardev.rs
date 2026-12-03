//! Guest `/dev` character-device files backed by [`NvidiaProxy`] and [`DxgProxy`].
//!
//! Plugs the proxies into the `rvisor-kernel-fs` custom-kind seam: a path open
//! opens the host node in the broker ([`FileOps::on_open`]), `ioctl` copies its
//! parameter block through the caller's guest memory
//! ([`FileOps::ioctl_with_memory`]), and the last close of the open file
//! description releases the broker descriptor ([`FileOps::release`]) once no guest
//! mapping of it is left. `mmap` ([`FileOps::mmap`], with a [`DeviceRegistry`]) hands the
//! platform a duplicate of the broker descriptor to map in the stub at the guest address.
//! Guest-visible device numbers are virtual (`nvidia0..N`, fixed majors).
//!
//! Blocking `poll`/`select` and `epoll` on NVIDIA files: readiness is the broker's poll
//! latch, taken (read and cleared) by every readiness check, like `nvidia_poll`'s dataless
//! event flag. One host thread per installed proxy blocks on the broker's
//! [`PollNotifier`] and wakes every registered waiter, which then re-checks. Without a
//! notifier (for example a test transport that supplies none) blocking `poll` only returns on
//! its timeout and `epoll_ctl(ADD)` fails with `EPERM`. When the broker connection ends the
//! thread wakes the waiters a last time and exits; their re-check then reports `POLLERR`.
//!
//! The notification does not say which descriptor fired, so a wake goes to every NVIDIA
//! waiter. Unlike Linux, an `EPOLLET` interest on an NVIDIA file whose readiness is still
//! level (undequeued event data) is reported again whenever any NVIDIA file gets an event.
//!
//! `nvidia-uvm`'s `uvm_fops` and `dxgkrnl` have no `.poll`, so as on Linux `poll` reports
//! them always ready (`DEFAULT_POLLMASK`, `/dev/nvidia-uvm` here) and `epoll_ctl(ADD)`
//! fails with `EPERM`; the broker never arms `/dev/nvidia-uvm` (its own `epoll` would refuse it).

use std::collections::BTreeMap;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_SHARED};
use rvisor_kernel_core::CacheMode;
#[cfg(target_os = "linux")]
use rvisor_kernel_fs::DeviceIo;
use rvisor_kernel_fs::{
    CreateInodeSpec, DeviceMapping, FileKind, FileOpContext, FileOps, Filesystem, GuestMemoryIo,
    IoctlFileContext, MmapRequest, O_ACCMODE, OpenFlags, PollEvents, ReadinessListener, Stat, Vfs,
    makedev,
};
use rvisor_kernel_table::RegisteredThread;

use crate::dxg::{DxgError, DxgProxy};
use crate::nvidia::{IoctlCaller, NvidiaProxy};
use crate::passthrough::{
    BrokerRole, BrokerTransport, GuestFd, GuestMemory, GuestPin, PassthroughError, PollNotifier,
};
use crate::pinned::AddressSpaceId;

pub use crate::chardev_handover::{
    MAX_CHARDEV_HANDOVER_LEASE_FDS, MAX_CHARDEV_HANDOVER_PROXY_STATE_BYTES,
    NVIDIA_CHARDEV_HANDOVER_MAGIC, NVIDIA_CHARDEV_HANDOVER_VERSION, NvidiaChardevHandoverState,
    install_nvidia_devices_from_handover,
};

/// File kind of `/dev/nvidiactl`, `/dev/nvidia<N>`, and `/dev/nvidia-uvm`.
pub const NVIDIA_FILE_KIND: FileKind = FileKind::GPU_NVIDIA;
/// File kind of `/dev/dxg`.
pub const DXG_FILE_KIND: FileKind = FileKind::GPU_DXG;

/// NVIDIA frontend major (`nvidiactl` is minor 255, GPUs are minors `0..N`).
pub const NVIDIA_MAJOR: u32 = 195;
pub const NVIDIA_CTL_MINOR: u32 = 255;
/// Virtual `/dev/nvidia-uvm` major (dynamic on the host, fixed in the guest).
pub const NVIDIA_UVM_MAJOR: u32 = 510;
/// Virtual `/dev/dxg` misc-device number (dynamic minor on the host).
pub const DXG_MAJOR: u32 = 10;
pub const DXG_MINOR: u32 = 63;

pub(crate) const NODE_CTL: u64 = u64::MAX;
pub(crate) const NODE_UVM: u64 = u64::MAX - 1;
const NODE_DXG: u64 = 0;
const NVIDIA_POLL_EVENTS: u32 = PollEvents::IN.0 | PollEvents::PRI.0;
/// Linux `DEFAULT_POLLMASK` (`POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM`) for files without `.poll`.
const DEFAULT_POLLMASK: PollEvents = PollEvents(0x0145);

/// Host descriptors the platform may map into a guest (`MapSource::Device`). The warden
/// backs it with its `PtracePlatform`'s `BackingRegistry::register_device` /
/// `unregister_device`.
pub trait DeviceRegistry: Send + Sync {
    /// Take `fd` and return the `device_id` naming it.
    fn register(&self, fd: OwnedFd) -> Result<u32, Errno>;
    /// Forget `device_id` (called once no guest mapping of it is left).
    fn unregister(&self, device_id: u32);
}

/// Register [`NVIDIA_FILE_KIND`] in `vfs` and create `nvidiactl`, `nvidia-uvm`,
/// and `nvidia0..N` (one per assigned GPU) in `dev`, the sandbox's devfs. A guest
/// `mmap` of these files is `ENODEV`; [`install_nvidia_devices_mappable`] allows it.
/// Starts the readiness thread when the broker sends poll notifications (at most once per
/// proxy: the transport refuses a second notifier).
pub fn install_nvidia_devices<B: BrokerTransport + 'static>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: &Filesystem,
    proxy: Arc<NvidiaProxy<B>>,
) -> Result<Arc<NvidiaDeviceFile<B>>, Errno> {
    install(vfs, thread, dev, proxy, None)
}

/// [`install_nvidia_devices`] with guest `mmap` of the device files, each mapping a
/// broker descriptor registered in `registry`.
pub fn install_nvidia_devices_mappable<B: BrokerTransport + 'static>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: &Filesystem,
    proxy: Arc<NvidiaProxy<B>>,
    registry: Arc<dyn DeviceRegistry>,
) -> Result<Arc<NvidiaDeviceFile<B>>, Errno> {
    install(vfs, thread, dev, proxy, Some(registry))
}

fn install<B: BrokerTransport + 'static>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: &Filesystem,
    proxy: Arc<NvidiaProxy<B>>,
    registry: Option<Arc<dyn DeviceRegistry>>,
) -> Result<Arc<NvidiaDeviceFile<B>>, Errno> {
    let gpus = proxy.assigned_gpus().len() as u32;
    let mut created: Vec<Vec<u8>> = Vec::with_capacity(gpus as usize + 2);
    let rollback = |created: &[Vec<u8>]| {
        for prev in created.iter().rev() {
            let _ = dev.unlink(thread, dev.root_dentry(), prev);
        }
    };
    let mut create = |name: &[u8], rdev: u64, tag: u64| -> Result<(), Errno> {
        if let Err(err) = add_node(thread, dev, name, rdev, NVIDIA_FILE_KIND, tag) {
            rollback(&created);
            return Err(err);
        }
        created.push(name.to_vec());
        Ok(())
    };
    let ctl = makedev(NVIDIA_MAJOR, NVIDIA_CTL_MINOR);
    create(b"nvidiactl", ctl, NODE_CTL)?;
    let uvm = makedev(NVIDIA_UVM_MAJOR, 0);
    create(b"nvidia-uvm", uvm, NODE_UVM)?;
    for minor in 0..gpus {
        let name = format!("nvidia{minor}");
        let rdev = makedev(NVIDIA_MAJOR, minor);
        create(name.as_bytes(), rdev, u64::from(minor))?;
    }
    let notifier = match proxy.passthrough().broker().poll_notifier() {
        Ok(notifier) => notifier,
        Err(e) => {
            rollback(&created);
            return Err(passthrough_errno(&e));
        }
    };
    let waiters = match notifier.map(spawn_poll_waker).transpose() {
        Ok(waiters) => waiters,
        Err(_) => {
            rollback(&created);
            return Err(Errno::EAGAIN);
        }
    };
    let file = Arc::new(NvidiaDeviceFile {
        proxy,
        waiters,
        registry,
        leases: Mutex::new(BTreeMap::new()),
        handed_over: Arc::new(AtomicBool::new(false)),
    });
    if let Err(err) =
        vfs.try_register_file_ops(NVIDIA_FILE_KIND, Arc::clone(&file) as Arc<dyn FileOps>)
    {
        rollback(&created);
        return Err(err);
    }
    Ok(file)
}

/// Readiness listeners of blocked `poll`/`epoll` callers on NVIDIA files.
#[derive(Default)]
pub(crate) struct PollWaiters {
    next: AtomicU64,
    list: Mutex<Vec<(u64, Arc<dyn ReadinessListener>)>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PollWaiters {
    fn add(&self, listener: Arc<dyn ReadinessListener>) -> u64 {
        let token = self.next.fetch_add(1, Ordering::Relaxed);
        self.list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((token, listener));
        token
    }

    fn remove(&self, token: u64) {
        self.list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(t, _)| *t != token);
    }

    fn len(&self) -> usize {
        self.list.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Wake every waiter outside the list lock; each re-checks its own descriptor.
    fn wake_all(&self) {
        let snapshot: Vec<_> = self
            .list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, l)| Arc::clone(l))
            .collect();
        for listener in snapshot {
            listener.on_ready(PollEvents::EMPTY);
        }
    }
}

/// One thread per proxy: wake all waiters per broker notification, and once more at the end.
pub(crate) fn spawn_poll_waker(
    mut notifier: Box<dyn PollNotifier>,
) -> io::Result<Arc<PollWaiters>> {
    let waiters = Arc::new(PollWaiters::default());
    let bg = Arc::clone(&waiters);
    let handle = thread::Builder::new()
        .name("gpu-poll-wake".into())
        .spawn(move || {
            while notifier.wait() {
                bg.wake_all();
            }
            bg.wake_all();
        })?;
    *waiters.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    Ok(waiters)
}

/// Handle on a proxy's `gpu-poll-wake` thread that outlives the proxy (for teardown checks).
#[derive(Clone)]
pub struct PollWaker(Arc<PollWaiters>);

impl PollWaker {
    /// Whether the thread has exited (it does once the broker connection ends).
    pub fn is_finished(&self) -> bool {
        let thread = self.0.thread.lock().unwrap_or_else(|e| e.into_inner());
        thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

/// Register [`DXG_FILE_KIND`] in `vfs` and create `dxg` in `dev`, the sandbox's devfs.
pub fn install_dxg_device<B: BrokerTransport + 'static>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: &Filesystem,
    proxy: Arc<DxgProxy<B>>,
) -> Result<(), Errno> {
    let file = DxgDeviceFile {
        proxy,
        opens: Mutex::new(0),
    };
    vfs.register_file_ops(DXG_FILE_KIND, Arc::new(file));
    let rdev = makedev(DXG_MAJOR, DXG_MINOR);
    add_node(thread, dev, b"dxg", rdev, DXG_FILE_KIND, NODE_DXG)
}

pub(crate) fn add_node(
    thread: &RegisteredThread,
    dev: &Filesystem,
    name: &[u8],
    rdev: u64,
    kind: FileKind,
    tag: u64,
) -> Result<(), Errno> {
    let spec = CreateInodeSpec::char_dev(0o666, rdev, kind, tag);
    dev.create_entry(thread, dev.root_dentry(), name, &spec, false)
        .map(|_| ())
}

/// NVIDIA device file: one broker descriptor per open file description,
/// keyed by its [`GuestFd`] side-table id in `backend_id`; the node tag sits in `backend_aux`.
/// The descriptor is closed when the file is released and its last mapping is gone, as a
/// Linux `vma` keeps its file open.
pub struct NvidiaDeviceFile<B: BrokerTransport + 'static> {
    proxy: Arc<NvidiaProxy<B>>,
    waiters: Option<Arc<PollWaiters>>,
    registry: Option<Arc<dyn DeviceRegistry>>,
    /// The open files' share of each broker descriptor; every mapping holds another.
    leases: Mutex<BTreeMap<u32, Arc<FdLease<B>>>>,
    /// Shared handover flag: once set on outgoing Warden A after standby commit,
    /// dropping any [`FdLease`] skips `proxy.close_fd` so broker descriptors now
    /// owned by Warden B remain open.
    handed_over: Arc<AtomicBool>,
}

impl<B: BrokerTransport + 'static> NvidiaDeviceFile<B> {
    pub(crate) fn from_handover_parts(
        proxy: Arc<NvidiaProxy<B>>,
        waiters: Option<Arc<PollWaiters>>,
        registry: Option<Arc<dyn DeviceRegistry>>,
        open_lease_fds: &[u32],
    ) -> Self {
        let handed_over = Arc::new(AtomicBool::new(false));
        let mut leases = BTreeMap::new();
        for &fd in open_lease_fds {
            leases.insert(
                fd,
                Arc::new(FdLease {
                    proxy: Arc::clone(&proxy),
                    fd: GuestFd(fd),
                    handed_over: Arc::clone(&handed_over),
                }),
            );
        }
        Self {
            proxy,
            waiters,
            registry,
            leases: Mutex::new(leases),
            handed_over,
        }
    }

    /// Number of registered `poll`/`epoll` waiters (for teardown checks).
    pub fn poll_waiter_count(&self) -> usize {
        self.waiters.as_ref().map_or(0, |w| w.len())
    }

    /// The readiness thread, if the broker sends notifications.
    pub fn poll_waker(&self) -> Option<PollWaker> {
        self.waiters.as_ref().map(|w| PollWaker(Arc::clone(w)))
    }

    /// Marks this device file as handed over to a standby warden so that
    /// dropping any remaining `FdLease` skips `proxy.close_fd`.
    pub fn mark_handed_over(&self) {
        self.handed_over.store(true, Ordering::Release);
        self.proxy.relinquish_card_pins();
    }

    /// Whether [`Self::mark_handed_over`] has been called.
    pub fn is_handed_over(&self) -> bool {
        self.handed_over.load(Ordering::Acquire)
    }

    /// The underlying [`NvidiaProxy`].
    pub fn proxy(&self) -> &Arc<NvidiaProxy<B>> {
        &self.proxy
    }

    /// Sorted [`GuestFd`] ids currently held in `self.leases`.
    pub fn open_lease_fds(&self) -> Vec<u32> {
        self.lock_leases().keys().copied().collect()
    }

    /// Quiesces the underlying [`NvidiaProxy`], drains in-flight ioctls up to
    /// `timeout`, and exports a validated [`NvidiaChardevHandoverState`].
    ///
    /// On error after quiescing, clears the upgrade fence before returning so
    /// Warden A can continue serving.
    pub fn quiesce_and_export_handover(
        &self,
        timeout: Duration,
    ) -> Result<NvidiaChardevHandoverState, PassthroughError> {
        let proxy_state = self.proxy.quiesce_and_export_upgrade_state(timeout)?;
        let open_lease_fds = self.open_lease_fds();
        let state = NvidiaChardevHandoverState {
            proxy_state,
            open_lease_fds,
        };
        if let Err(err) = state.validate() {
            self.proxy.resume_after_aborted_upgrade();
            return Err(err);
        }
        Ok(state)
    }

    /// Clears the upgrade quiesce fence after an aborted handover so Warden A
    /// resumes normal ioctl service.
    pub fn resume_after_aborted_handover(&self) {
        self.proxy.resume_after_aborted_upgrade();
    }

    /// Promotes a standby proxy to `Active` after broker `CommitActive` succeeds.
    pub fn commit_active(&self) {
        self.proxy.commit_active();
    }

    /// Best-effort warden-side `MAP_SHARED` view of a restored GPU device
    /// descriptor for fault-tolerant `copy_in` / `copy_out`.
    #[cfg(target_os = "linux")]
    pub fn map_restored_device_io(
        &self,
        fd: &OwnedFd,
        offset: u64,
        len: u64,
        page_size: u64,
        may_write: bool,
    ) -> Option<Arc<dyn DeviceIo>> {
        map_warden_device_io(fd, offset, len, page_size, may_write)
    }
}

struct FdLease<B: BrokerTransport> {
    proxy: Arc<NvidiaProxy<B>>,
    fd: GuestFd,
    handed_over: Arc<AtomicBool>,
}

impl<B: BrokerTransport> Drop for FdLease<B> {
    fn drop(&mut self) {
        if !self.handed_over.load(Ordering::Acquire) {
            let _ = self.proxy.close_fd(self.fd);
        }
    }
}

#[cfg(target_os = "linux")]
struct GpuDeviceIo(rvisor_warden_gpuio::DeviceMemoryView);

#[cfg(target_os = "linux")]
impl DeviceIo for GpuDeviceIo {
    fn read(&self, offset: u64, dst: &mut [u8]) -> Result<usize, i32> {
        self.0.read(offset, dst)
    }

    fn write(&self, offset: u64, src: &[u8]) -> Result<usize, i32> {
        self.0.write(offset, src)
    }
}

/// Best-effort warden-side `MAP_SHARED` view of an exported frontend GPU device descriptor
/// for fault-tolerant `copy_in` / `copy_out`. Returns `None` if the warden cannot map the
/// range (e.g. a non-readable BAR) so the guest `mmap` itself still succeeds.
#[cfg(target_os = "linux")]
fn map_warden_device_io(
    fd: &OwnedFd,
    offset: u64,
    len: u64,
    page_size: u64,
    may_write: bool,
) -> Option<Arc<dyn DeviceIo>> {
    let map_len = usize::try_from(len.div_ceil(page_size).checked_mul(page_size)?).ok()?;
    let view =
        rvisor_warden_gpuio::DeviceMemoryView::map(fd.as_fd(), offset, map_len, may_write, None)
            .or_else(|_| {
                if may_write {
                    rvisor_warden_gpuio::DeviceMemoryView::map(
                        fd.as_fd(),
                        offset,
                        map_len,
                        false,
                        None,
                    )
                } else {
                    Err(0)
                }
            })
            .ok()?;
    Some(Arc::new(GpuDeviceIo(view)))
}

/// One guest mapping's hold: unregisters the device, then lets the lease go.
struct MappingHold<B: BrokerTransport> {
    registry: Arc<dyn DeviceRegistry>,
    device_id: u32,
    uvm_mapping_id: Option<u64>,
    _lease: Arc<FdLease<B>>,
}

impl<B: BrokerTransport> Drop for MappingHold<B> {
    fn drop(&mut self) {
        if let Some(id) = self.uvm_mapping_id {
            self._lease.proxy.remove_uvm_mapping(id);
        }
        self.registry.unregister(self.device_id);
    }
}

impl<B: BrokerTransport + 'static> NvidiaDeviceFile<B> {
    fn drop_lease(&self, backend_id: u64) {
        let lease = self.lock_leases().remove(&(backend_id as u32));
        drop(lease);
    }

    fn lock_leases(&self) -> std::sync::MutexGuard<'_, BTreeMap<u32, Arc<FdLease<B>>>> {
        self.leases.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl<B: BrokerTransport + 'static> FileOps for NvidiaDeviceFile<B> {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        ctx.fs.ok_or(Errno::EBADF)?.stat_inode(ctx.inode)
    }

    fn on_open(
        &self,
        _thread: &RegisteredThread,
        node: u64,
        flags: OpenFlags,
    ) -> Result<(u64, u64), Errno> {
        let host_flags = flags.bits() & O_ACCMODE;
        let opened = match node {
            NODE_CTL => self.proxy.open_ctl(host_flags),
            NODE_UVM => self.proxy.open_uvm(host_flags),
            minor => {
                let minor = u32::try_from(minor).map_err(|_| Errno::ENXIO)?;
                self.proxy.open_gpu(minor, host_flags)
            }
        };
        let guest_fd = opened.map_err(|e| passthrough_errno(&e))?.guest_fd;
        let passthrough = self.proxy.passthrough();
        if node != NODE_UVM
            && let Err(e) = passthrough.arm_poll(guest_fd, NVIDIA_POLL_EVENTS)
        {
            let _ = self.proxy.close_fd(guest_fd);
            return Err(passthrough_errno(&e));
        }
        let lease = Arc::new(FdLease {
            proxy: Arc::clone(&self.proxy),
            fd: guest_fd,
            handed_over: Arc::clone(&self.handed_over),
        });
        self.lock_leases().insert(guest_fd.0, lease);
        Ok((u64::from(guest_fd.0), node))
    }

    fn abort_open(&self, _thread: &RegisteredThread, backend_id: u64, _backend_aux: u64) {
        self.drop_lease(backend_id);
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        if !ctx.flags.contains(OpenFlags::PATH) {
            self.drop_lease(ctx.backend_id);
        }
    }

    /// gVisor `frontend_mmap.go` / `uvm_mmap.go`, with the checks the driver makes done
    /// here: a frontend file maps only the mmap context its own `NV_ESC_RM_MAP_MEMORY`
    /// (or mapped `NV_ESC_RM_ALLOC_MEMORY`) created, at offset 0 and that length
    /// (`nvidia_mmap_helper`); `/dev/nvidia-uvm` only at address == offset.
    fn mmap(&self, ctx: &FileOpContext<'_>, req: &MmapRequest) -> Result<DeviceMapping, Errno> {
        let registry = self.registry.as_ref().ok_or(Errno::ENODEV)?;
        if req.flags & MAP_SHARED == 0 || req.page_size == 0 {
            return Err(Errno::EINVAL);
        }
        let passthrough = self.proxy.passthrough();
        if passthrough.role() != BrokerRole::Active {
            return Err(passthrough_errno(&PassthroughError::StandbyRoleViolation(
                "mmap",
            )));
        }
        let _gate_guard = self
            .proxy
            .gate()
            .enter_operation(false, true)
            .map_err(|e| passthrough_errno(&e))?;
        let _in_flight = passthrough
            .in_flight_tracker()
            .enter()
            .map_err(|e| passthrough_errno(&e))?;
        let guest_fd = GuestFd(ctx.backend_id as u32);
        let uvm_len = if ctx.backend_aux == NODE_UVM {
            let fixed = req.flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
            if !fixed || req.addr != req.offset {
                return Err(Errno::EINVAL);
            }
            let rounded = req
                .len
                .div_ceil(req.page_size)
                .checked_mul(req.page_size)
                .ok_or(Errno::ENOMEM)?;
            Some(rounded)
        } else {
            let pages = |n: u64| n.div_ceil(req.page_size);
            let len = self.proxy.mmap_length(guest_fd).ok_or(Errno::EINVAL)?;
            if req.offset != 0 || pages(req.len) != pages(len) {
                return Err(Errno::EINVAL);
            }
            None
        };
        let lease = self
            .lock_leases()
            .get(&guest_fd.0)
            .cloned()
            .ok_or(Errno::EBADF)?;
        let entry = passthrough.lookup_fd(guest_fd).ok_or(Errno::EBADF)?;
        let fd = passthrough
            .broker()
            .export_device_fd(entry.broker_fd)
            .map_err(|e| passthrough_errno(&e))?;
        #[cfg(target_os = "linux")]
        let io = if ctx.backend_aux == NODE_UVM {
            // Do not map `/dev/nvidia-uvm` in the warden: on real R580 hardware (recorded
            // in `crates/rvisor-warden-gpu/BENCHMARKS.md`), `nvidia-uvm` rejects a second
            // process mapping the same VA range with `EADDRINUSE`, which would cause the
            // guest stub's `Platform::map` of `/dev/nvidia-uvm` to fail. Frontend nodes
            // (`nvidiactl` / `nvidia<N>`) permit multi-process `mmap` (per `q3`).
            None
        } else {
            map_warden_device_io(
                &fd,
                req.offset,
                req.len,
                req.page_size,
                ctx.flags.is_writable(),
            )
        };
        #[cfg(not(target_os = "linux"))]
        let io = None;
        let device_id = registry.register(fd)?;
        let uvm_mapping_id = uvm_len.map(|len| self.proxy.record_uvm_mapping(guest_fd, len));
        Ok(DeviceMapping {
            device_id,
            offset: req.offset,
            // Not applied by the platform: the driver's own `mmap` picks the caching.
            cache_mode: CacheMode::Uncached,
            path: None,
            io,
            hold: Arc::new(MappingHold {
                registry: Arc::clone(registry),
                device_id,
                uvm_mapping_id,
                _lease: lease,
            }),
        })
    }

    fn ioctl_with_memory(
        &self,
        ctx: &IoctlFileContext<'_>,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        let param_len = if ctx.backend_aux == NODE_UVM {
            self.proxy.uvm_param_len(cmd).ok_or(Errno::EINVAL)?
        } else {
            ((cmd >> 16) & 0x3FFF) as usize
        };
        let guest_fd = GuestFd(ctx.backend_id as u32);
        // A descriptor number embedded in the parameter block names a file in the caller's
        // table; only an opened (not `O_PATH`) NVIDIA file of this proxy resolves.
        let embedded_fd = |fd: i32| {
            let file = mem.pin_fd(u32::try_from(fd).ok()?).ok()?;
            (file.kind == NVIDIA_FILE_KIND && !file.flags.contains(OpenFlags::PATH))
                .then_some(GuestFd(file.backend_id as u32))
        };
        let ret = self
            .proxy
            .ioctl_with_fds(
                IoctlCaller::Guest,
                guest_fd,
                cmd,
                arg,
                param_len,
                &SeamMemory(mem),
                &embedded_fd,
            )
            .map_err(|e| passthrough_errno(&e))?;
        ioctl_result(ret)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        if ctx.flags.contains(OpenFlags::PATH) {
            return PollEvents::NVAL;
        }
        if ctx.backend_aux == NODE_UVM {
            return DEFAULT_POLLMASK;
        }
        let guest_fd = GuestFd(ctx.backend_id as u32);
        match self.proxy.passthrough().take_poll_latch(guest_fd) {
            Ok(bits) => PollEvents(bits),
            Err(_) => PollEvents::ERR,
        }
    }

    fn register_waiter(
        &self,
        _ctx: &FileOpContext<'_>,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        let waiters = self.waiters.as_ref().ok_or(Errno::EPERM)?;
        Ok(waiters.add(listener))
    }

    fn unregister_waiter(&self, _ctx: &FileOpContext<'_>, token: u64) {
        if let Some(waiters) = &self.waiters {
            waiters.remove(token);
        }
    }

    fn supports_epoll(&self, ctx: &FileOpContext<'_>) -> bool {
        self.waiters.is_some()
            && ctx.backend_aux != NODE_UVM
            && !ctx.flags.contains(OpenFlags::PATH)
    }
}

/// `/dev/dxg` device file: every open shares the proxy's one broker
/// descriptor (`dxgkrnl` keeps one `dxgprocess` per host process), closed on the last release.
pub struct DxgDeviceFile<B: BrokerTransport> {
    proxy: Arc<DxgProxy<B>>,
    opens: Mutex<u64>,
}

impl<B: BrokerTransport> DxgDeviceFile<B> {
    fn drop_open(&self) {
        let mut opens = self.opens.lock().unwrap_or_else(|e| e.into_inner());
        *opens = opens.saturating_sub(1);
        if *opens == 0 {
            let _ = self.proxy.close();
        }
    }
}

impl<B: BrokerTransport> FileOps for DxgDeviceFile<B> {
    fn read(&self, _ctx: &FileOpContext<'_>, _buf: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _ctx: &FileOpContext<'_>, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EINVAL)
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        ctx.fs.ok_or(Errno::EBADF)?.stat_inode(ctx.inode)
    }

    fn on_open(
        &self,
        _thread: &RegisteredThread,
        node: u64,
        _flags: OpenFlags,
    ) -> Result<(u64, u64), Errno> {
        let mut opens = self.opens.lock().unwrap_or_else(|e| e.into_inner());
        if *opens == 0 {
            self.proxy.open().map_err(|e| dxg_errno(&e))?;
        }
        *opens += 1;
        Ok((node, 0))
    }

    fn abort_open(&self, _thread: &RegisteredThread, _backend_id: u64, _backend_aux: u64) {
        self.drop_open();
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        if !ctx.flags.contains(OpenFlags::PATH) {
            self.drop_open();
        }
    }

    fn ioctl_with_memory(
        &self,
        _ctx: &IoctlFileContext<'_>,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        let ret = self
            .proxy
            .ioctl(cmd, arg, &SeamMemory(mem))
            .map_err(|e| dxg_errno(&e))?;
        ioctl_result(ret)
    }
}

struct SeamMemory<'a>(&'a dyn GuestMemoryIo);

impl GuestMemory for SeamMemory<'_> {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
        self.0
            .copy_in(addr, buf)
            .map_err(|_| PassthroughError::GuestMemoryFault {
                addr,
                len: buf.len(),
            })
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
        self.0
            .copy_out(addr, data)
            .map_err(|_| PassthroughError::GuestMemoryFault {
                addr,
                len: data.len(),
            })
    }

    fn pin_backing(&self, addr: u64, len: u64, write: bool) -> Result<GuestPin, PassthroughError> {
        let pinned = self.0.pin_backing(addr, len, write).map_err(|e| match e {
            Errno::EFAULT | Errno::ENOMEM | Errno::EACCES => PassthroughError::GuestMemoryFault {
                addr,
                len: usize::try_from(len).unwrap_or(usize::MAX),
            },
            other => PassthroughError::InvalidArgument(format!(
                "pin_backing failed at 0x{addr:x} (len {len}): errno {}",
                other.0
            )),
        })?;
        let hold = pinned.hold;
        Ok(GuestPin::new(
            pinned.extent,
            AddressSpaceId(pinned.space_id),
            move || drop(hold),
        ))
    }
}

fn ioctl_result(ret: i32) -> Result<u64, Errno> {
    if ret < 0 {
        Err(ret.checked_neg().map_or(Errno::EIO, Errno))
    } else {
        Ok(ret as u64)
    }
}

/// Guest errno for a proxy error; unknown or denied ioctls are `EINVAL`, as in gVisor's nvproxy.
fn passthrough_errno(err: &PassthroughError) -> Errno {
    match err {
        PassthroughError::GuestMemoryFault { .. } => Errno::EFAULT,
        PassthroughError::ArenaExhausted { .. } => Errno::ENOMEM,
        PassthroughError::UnknownGuestFd(_) | PassthroughError::UnknownBrokerFd(_) => Errno::EBADF,
        PassthroughError::DeviceNotAssigned(_) => Errno::ENXIO,
        PassthroughError::BrokerErrno { errno, .. } if *errno > 0 => Errno(*errno),
        PassthroughError::StandbyRoleViolation(_)
        | PassthroughError::BrokerNotActive(_)
        | PassthroughError::Fenced
        | PassthroughError::DrainTimedOut { .. } => Errno::EIO,
        _ => Errno::EINVAL,
    }
}

fn dxg_errno(err: &DxgError) -> Errno {
    match err.errno() {
        errno if errno > 0 => Errno(errno),
        _ => Errno::EIO,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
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
    use crate::passthrough::{
        AtomicGuestMemory, CapabilityMask, VirtualDeviceKind, identity_fd_table,
    };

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
}
