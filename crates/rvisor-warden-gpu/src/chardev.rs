//! Guest `/dev` character-device files backed by [`NvidiaProxy`] and [`DxgProxy`].
//!
//! Plugs the proxies into the `rvisor-kernel-fs` custom-kind seam: a path open
//! opens the host node in the broker ([`FileOps::on_open`]), `ioctl` copies its
//! parameter block through the caller's guest memory
//! ([`FileOps::ioctl_with_memory`]), and the last close of the open file
//! description releases the broker descriptor ([`FileOps::release`]).
//! Guest-visible device numbers are virtual (`nvidia0..N`, fixed majors).
//!
//! Blocking `poll`/`select` and `epoll` on NVIDIA files: readiness is the broker's poll
//! latch, taken (read and cleared) by every readiness check, like `nvidia_poll`'s dataless
//! event flag. One host thread per installed proxy blocks on the broker's
//! [`PollNotifier`] and wakes every registered waiter, which then re-checks. Without a
//! notifier (an `N - 1` broker) blocking `poll` only returns on its timeout and
//! `epoll_ctl(ADD)` fails with `EPERM`. When the broker connection ends the thread wakes
//! the waiters a last time and exits; their re-check then reports `POLLERR`.
//!
//! The notification does not say which descriptor fired, so a wake goes to every NVIDIA
//! waiter. Unlike Linux, an `EPOLLET` interest on an NVIDIA file whose readiness is still
//! level (undequeued event data) is reported again whenever any NVIDIA file gets an event.
//!
//! `nvidia-uvm`'s `uvm_fops` and `dxgkrnl` have no `.poll`, so as on Linux `poll` reports
//! them always ready (`DEFAULT_POLLMASK`, `/dev/nvidia-uvm` here) and `epoll_ctl(ADD)`
//! fails with `EPERM`; the broker never arms `/dev/nvidia-uvm` (its own `epoll` would refuse it).

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    CreateInodeSpec, FileKind, FileOpContext, FileOps, Filesystem, GuestMemoryIo, O_ACCMODE,
    OpenFlags, PollEvents, ReadinessListener, Stat, Vfs, makedev,
};
use rvisor_kernel_table::RegisteredThread;

use crate::dxg::{DxgError, DxgProxy};
use crate::nvidia::{IoctlCaller, NvidiaProxy};
use crate::passthrough::{BrokerTransport, GuestFd, GuestMemory, PassthroughError, PollNotifier};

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
/// Linux `DEFAULT_POLLMASK` (`POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM`) for files without `.poll`.
const DEFAULT_POLLMASK: PollEvents = PollEvents(0x0145);

/// Register [`NVIDIA_FILE_KIND`] in `vfs` and create `nvidiactl`, `nvidia-uvm`,
/// and `nvidia0..N` (one per assigned GPU) in `dev`, the sandbox's devfs.
/// Starts the readiness thread when the broker sends poll notifications (at most once per
/// proxy: the transport refuses a second notifier).
pub fn install_nvidia_devices<B: BrokerTransport + 'static>(
    vfs: &Vfs,
    thread: &RegisteredThread,
    dev: &Filesystem,
    proxy: Arc<NvidiaProxy<B>>,
) -> Result<Arc<NvidiaDeviceFile<B>>, Errno> {
    let gpus = proxy.assigned_gpus().len() as u32;
    let notifier = proxy
        .passthrough()
        .broker()
        .poll_notifier()
        .map_err(|e| passthrough_errno(&e))?;
    let waiters = notifier
        .map(spawn_poll_waker)
        .transpose()
        .map_err(|_| Errno::EAGAIN)?;
    let file = Arc::new(NvidiaDeviceFile { proxy, waiters });
    vfs.register_file_ops(NVIDIA_FILE_KIND, Arc::clone(&file) as Arc<dyn FileOps>);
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
    Ok(file)
}

/// Readiness listeners of blocked `poll`/`epoll` callers on NVIDIA files.
#[derive(Default)]
struct PollWaiters {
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
fn spawn_poll_waker(mut notifier: Box<dyn PollNotifier>) -> io::Result<Arc<PollWaiters>> {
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
pub struct NvidiaDeviceFile<B: BrokerTransport> {
    proxy: Arc<NvidiaProxy<B>>,
    waiters: Option<Arc<PollWaiters>>,
}

impl<B: BrokerTransport> NvidiaDeviceFile<B> {
    /// Number of registered `poll`/`epoll` waiters (for teardown checks).
    pub fn poll_waiter_count(&self) -> usize {
        self.waiters.as_ref().map_or(0, |w| w.len())
    }

    /// The readiness thread, if the broker sends notifications.
    pub fn poll_waker(&self) -> Option<PollWaker> {
        self.waiters.as_ref().map(|w| PollWaker(Arc::clone(w)))
    }
}

impl<B: BrokerTransport> FileOps for NvidiaDeviceFile<B> {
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
        Ok((u64::from(guest_fd.0), node))
    }

    fn abort_open(&self, _thread: &RegisteredThread, backend_id: u64, _backend_aux: u64) {
        let _ = self.proxy.close_fd(GuestFd(backend_id as u32));
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        if !ctx.flags.contains(OpenFlags::PATH) {
            let _ = self.proxy.close_fd(GuestFd(ctx.backend_id as u32));
        }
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
