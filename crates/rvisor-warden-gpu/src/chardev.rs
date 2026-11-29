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
//! Not yet supported: blocking `poll`/`select` and `epoll` on NVIDIA files. The broker
//! only latches readiness for `TakePollLatch` and never notifies the warden, so there is
//! nothing to wake a waiter: a blocking `poll` sleeps until its timeout (forever for
//! `-1`) even after the broker latched an event, and `epoll_ctl(ADD)` fails with `EPERM`
//! (Linux accepts it). `/dev/dxg`
//! has no `.poll` in `dxgkrnl`, so its `EPERM` matches Linux.

use std::collections::BTreeMap;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_SHARED};
use rvisor_kernel_core::CacheMode;
use rvisor_kernel_fs::{
    CreateInodeSpec, DeviceMapping, FileKind, FileOpContext, FileOps, Filesystem, GuestMemoryIo,
    MmapRequest, O_ACCMODE, OpenFlags, PollEvents, Stat, Vfs, makedev,
};
use rvisor_kernel_table::RegisteredThread;

use crate::dxg::{DxgError, DxgProxy};
use crate::nvidia::{IoctlCaller, NvidiaProxy};
use crate::passthrough::{BrokerTransport, GuestFd, GuestMemory, PassthroughError};

/// File kind of `/dev/nvidiactl`, `/dev/nvidia<N>`, and `/dev/nvidia-uvm`.
pub const NVIDIA_FILE_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 16);
/// File kind of `/dev/dxg`.
pub const DXG_FILE_KIND: FileKind = FileKind(FileKind::CUSTOM_BASE + 17);

/// NVIDIA frontend major (`nvidiactl` is minor 255, GPUs are minors `0..N`).
pub const NVIDIA_MAJOR: u32 = 195;
pub const NVIDIA_CTL_MINOR: u32 = 255;
/// Virtual `/dev/nvidia-uvm` major (dynamic on the host, fixed in the guest).
pub const NVIDIA_UVM_MAJOR: u32 = 510;
/// Virtual `/dev/dxg` misc-device number (dynamic minor on the host).
pub const DXG_MAJOR: u32 = 10;
pub const DXG_MINOR: u32 = 63;

const NODE_CTL: u64 = u64::MAX;
const NODE_UVM: u64 = u64::MAX - 1;
const NODE_DXG: u64 = 0;
const NVIDIA_POLL_EVENTS: u32 = PollEvents::IN.0 | PollEvents::PRI.0;
const MMAP_PAGE: u64 = 4096;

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
pub fn install_nvidia_devices<B: BrokerTransport + 'static>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: &Filesystem,
    proxy: Arc<NvidiaProxy<B>>,
) -> Result<(), Errno> {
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
) -> Result<(), Errno> {
    install(vfs, thread, dev, proxy, Some(registry))
}

fn install<B: BrokerTransport + 'static>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: &Filesystem,
    proxy: Arc<NvidiaProxy<B>>,
    registry: Option<Arc<dyn DeviceRegistry>>,
) -> Result<(), Errno> {
    let gpus = proxy.assigned_gpus().len() as u32;
    let file = NvidiaDeviceFile {
        proxy,
        registry,
        leases: Mutex::new(BTreeMap::new()),
    };
    vfs.register_file_ops(NVIDIA_FILE_KIND, Arc::new(file));
    let ctl = makedev(NVIDIA_MAJOR, NVIDIA_CTL_MINOR);
    add_node(thread, dev, b"nvidiactl", ctl, NVIDIA_FILE_KIND, NODE_CTL)?;
    let uvm = makedev(NVIDIA_UVM_MAJOR, 0);
    add_node(thread, dev, b"nvidia-uvm", uvm, NVIDIA_FILE_KIND, NODE_UVM)?;
    for minor in 0..gpus {
        let name = format!("nvidia{minor}");
        let rdev = makedev(NVIDIA_MAJOR, minor);
        add_node(
            thread,
            dev,
            name.as_bytes(),
            rdev,
            NVIDIA_FILE_KIND,
            u64::from(minor),
        )?;
    }
    Ok(())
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

fn add_node(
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
    registry: Option<Arc<dyn DeviceRegistry>>,
    /// The open files' share of each broker descriptor; every mapping holds another.
    leases: Mutex<BTreeMap<u32, Arc<FdLease<B>>>>,
}

struct FdLease<B: BrokerTransport> {
    proxy: Arc<NvidiaProxy<B>>,
    fd: GuestFd,
}

impl<B: BrokerTransport> Drop for FdLease<B> {
    fn drop(&mut self) {
        let _ = self.proxy.close_fd(self.fd);
    }
}

/// One guest mapping's hold: unregisters the device, then lets the lease go.
struct MappingHold<B: BrokerTransport> {
    registry: Arc<dyn DeviceRegistry>,
    device_id: u32,
    _lease: Arc<FdLease<B>>,
}

impl<B: BrokerTransport> Drop for MappingHold<B> {
    fn drop(&mut self) {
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
        if let Err(e) = passthrough.arm_poll(guest_fd, NVIDIA_POLL_EVENTS) {
            let _ = self.proxy.close_fd(guest_fd);
            return Err(passthrough_errno(&e));
        }
        let lease = Arc::new(FdLease {
            proxy: Arc::clone(&self.proxy),
            fd: guest_fd,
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
        if req.flags & MAP_SHARED == 0 {
            return Err(Errno::EINVAL);
        }
        let guest_fd = GuestFd(ctx.backend_id as u32);
        if ctx.backend_aux == NODE_UVM {
            let fixed = req.flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
            if !fixed || req.addr != req.offset {
                return Err(Errno::EINVAL);
            }
        } else {
            let pages = |n: u64| n.div_ceil(MMAP_PAGE);
            let len = self.proxy.mmap_length(guest_fd).ok_or(Errno::EINVAL)?;
            if req.offset != 0 || pages(req.len) != pages(len) {
                return Err(Errno::EINVAL);
            }
        }
        let lease = self
            .lock_leases()
            .get(&guest_fd.0)
            .cloned()
            .ok_or(Errno::EBADF)?;
        let passthrough = self.proxy.passthrough();
        let entry = passthrough.lookup_fd(guest_fd).ok_or(Errno::EBADF)?;
        let fd = passthrough
            .broker()
            .export_device_fd(entry.broker_fd)
            .map_err(|e| passthrough_errno(&e))?;
        let device_id = registry.register(fd)?;
        Ok(DeviceMapping {
            device_id,
            offset: req.offset,
            // Not applied by the platform: the driver's own `mmap` picks the caching.
            cache_mode: CacheMode::Uncached,
            hold: Arc::new(MappingHold {
                registry: Arc::clone(registry),
                device_id,
                _lease: lease,
            }),
        })
    }

    fn ioctl_with_memory(
        &self,
        ctx: &FileOpContext<'_>,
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
        let guest_fd = GuestFd(ctx.backend_id as u32);
        match self.proxy.passthrough().take_poll_latch(guest_fd) {
            Ok(bits) => PollEvents(bits),
            Err(_) => PollEvents::ERR,
        }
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
        _ctx: &FileOpContext<'_>,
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
