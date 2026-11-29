//! The proxy, its broker child and the descriptor table behind the hooks.

use std::cell::UnsafeCell;
use std::ffi::{c_char, c_int};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::mem::{offset_of, size_of};
use std::ops::{Deref, DerefMut};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering::Relaxed};
use std::time::Instant;

use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    NvIoctlCardInfo, Nvos21Parameters, Nvos54Parameters, Nvos64Parameters,
};
use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::inventory::{NvidiaGpu, host_gpu_inventory};
use rvisor_warden_gpu::nvidia::{
    DeniedCall, GpuUuid, HostGpuConfig, IoctlCaller, NV_MAX_DEVICES, NV0000_CTRL_GPU_INVALID_ID,
    NvidiaProxy,
};
use rvisor_warden_gpu::passthrough::{
    BrokerTransport, CapabilityMask, GuestFd, GuestMemory, GuestPin, PassthroughError,
    VirtualDeviceKind,
};
use rvisor_warden_gpu::pinned::AddressSpaceId;

use crate::{ARMED, FDS, FLAGS, GUEST_MASK, PASS, entry, guest, real_close, real_openat, stats};

const ARENA_BASE: u64 = 0x0000_3a00_0000_0000;
const ARENA_STRIDE: u64 = 1 << 30;
const POLL_EVENTS: u32 = (libc::POLLIN | libc::POLLPRI) as u32;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Node {
    Ctl,
    Gpu(u32),
    Uvm,
    /// A node under the prefix that a sandbox does not get (`nvidia-modeset`, capabilities).
    Other,
}

impl Node {
    pub fn from_bits(bits: u32) -> Self {
        match bits {
            1 => Self::Ctl,
            2 => Self::Gpu(0),
            _ => Self::Uvm,
        }
    }

    fn bits(self) -> u32 {
        match self {
            Self::Ctl => 1,
            Self::Gpu(_) => 2,
            Self::Uvm | Self::Other => 3,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ctl => "ctl",
            Self::Gpu(_) => "gpu",
            Self::Uvm => "uvm",
            Self::Other => "other",
        }
    }
}

struct Config {
    root: String,
    prefix: String,
    broker: String,
    gpus: Option<Vec<u32>>,
    log: Option<String>,
    log_all: bool,
    passthrough: bool,
    broker_cpu: Option<usize>,
}

fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        let root = var("RVISOR_NV_DEV_ROOT").unwrap_or_default();
        let root = root.trim_end_matches('/').to_owned();
        Config {
            prefix: format!("{root}/dev/nvidia"),
            root,
            broker: var("RVISOR_NV_BROKER").unwrap_or_else(|| "rvisor-warden-gpuio".into()),
            gpus: var("RVISOR_NV_GPUS")
                .map(|v| v.split(',').filter_map(|m| m.trim().parse().ok()).collect()),
            log: var("RVISOR_NV_LOG"),
            log_all: var("RVISOR_NV_LOG_ALL").is_some(),
            passthrough: var("RVISOR_NV_PASSTHROUGH").is_some(),
            broker_cpu: var("RVISOR_NV_BROKER_CPU").and_then(|v| v.parse().ok()),
        }
    })
}

pub fn node_of(path: &[u8]) -> Option<Node> {
    let rest = path.strip_prefix(config().prefix.as_bytes())?;
    Some(match rest {
        b"ctl" => Node::Ctl,
        b"-uvm" => Node::Uvm,
        _ => match std::str::from_utf8(rest).ok().and_then(|s| s.parse().ok()) {
            Some(minor) => Node::Gpu(minor),
            None => Node::Other,
        },
    })
}

/// Appends one line to `RVISOR_NV_LOG`.
pub fn log(args: fmt::Arguments<'_>) {
    let Some(path) = &config().log else { return };
    let line = format!("{} {args}\n", PID.load(Relaxed));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// A lock a forked child can take over: the thread that held it is not in the child.
pub struct Spin<T> {
    held: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: `value` is only reached through a guard, and `held` admits one at a time.
unsafe impl<T: Send> Sync for Spin<T> {}

pub struct SpinGuard<'a, T>(&'a Spin<T>);

impl<T> Spin<T> {
    pub const fn new(value: T) -> Self {
        Self {
            held: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    pub fn lock(&self) -> SpinGuard<'_, T> {
        while self.held.swap(true, std::sync::atomic::Ordering::Acquire) {
            std::thread::yield_now();
        }
        SpinGuard(self)
    }

    /// For the only thread of a forked child.
    pub fn force_unlock(&self) {
        self.held.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl<T> Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard holds the lock.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard holds the lock.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        self.0.force_unlock();
    }
}

/// Serialises bring-up and every change to [`FDS`].
static TABLE: Spin<()> = Spin::new(());
static STATE: AtomicPtr<State> = AtomicPtr::new(std::ptr::null_mut());
static FAILED: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU32 = AtomicU32::new(0);
static PID: AtomicI32 = AtomicI32::new(0);

pub struct State {
    proxy: NvidiaProxy<GpuioBrokerTransport>,
    abi: DriverAbi,
    broker: Child,
}

pub fn get() -> Option<&'static State> {
    // SAFETY: a non-null pointer is a leaked `State` that is never freed.
    unsafe { STATE.load(Relaxed).as_ref() }
}

extern "C" fn forked_child() {
    TABLE.force_unlock();
    for e in &FDS {
        e.store(0, Relaxed);
    }
    // The parent's proxy stays allocated: its locks may be held by threads that are gone.
    STATE.store(std::ptr::null_mut(), Relaxed);
    FAILED.store(false, Relaxed);
    GENERATION.fetch_add(1, Relaxed);
    // SAFETY: plain system call.
    PID.store(unsafe { libc::getpid() }, Relaxed);
    stats::forked_child();
    crate::standin::forked_child();
}

fn init_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: both handlers are `extern "C"` functions that live as long as the library.
        unsafe {
            PID.store(libc::getpid(), Relaxed);
            libc::pthread_atfork(None, None, Some(forked_child));
            libc::atexit(at_exit);
        }
    });
}

pub fn passthrough() -> bool {
    config().passthrough
}

fn ensure() -> Result<&'static State, c_int> {
    if let Some(st) = get() {
        return Ok(st);
    }
    if FAILED.load(Relaxed) {
        return Err(libc::ENODEV);
    }
    init_once();
    let t0 = Instant::now();
    match State::start() {
        Ok(st) => {
            stats::note_start(t0.elapsed());
            let st = Box::leak(Box::new(st));
            STATE.store(st, Relaxed);
            Ok(st)
        }
        Err(err) => {
            eprintln!("nv_interpose: {err}");
            log(format_args!("start failed: {err}"));
            FAILED.store(true, Relaxed);
            Err(libc::ENODEV)
        }
    }
}

/// Writes the statistics, then ends the broker and waits for it: its descriptors are the
/// process's device files, and their release (the driver's teardown) belongs to this
/// process's lifetime as it does natively.
extern "C" fn at_exit() {
    stats::write();
    if let Some(st) = get() {
        let pid = st.broker.id() as libc::pid_t;
        // SAFETY: plain system calls on this process's own child.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    }
}

/// Same-branch fallback as the native probe: a driver without a profile of its own uses
/// the newest profile of its branch.
fn resolve_abi(version: &str) -> Result<DriverAbi, String> {
    let v = DriverVersion::parse(version).map_err(|e| e.to_string())?;
    if let Ok(abi) = DriverAbi::for_version(v, true) {
        return Ok(abi);
    }
    let nodes = DriverAbi::version_nodes().iter().map(|n| n.version);
    let newest = nodes
        .filter(|n| n.major == v.major)
        .max()
        .ok_or_else(|| format!("driver {v}: no ABI profile for its branch"))?;
    DriverAbi::for_version(newest, true).map_err(|e| e.to_string())
}

fn spawn_broker(cfg: &Config) -> Result<(Child, GpuioBrokerTransport), String> {
    let generation = GENERATION.load(Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-nv-interpose-{}-{generation}",
        PID.load(Relaxed)
    ));
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let socket = dir.join("broker.sock");
    let base = ARENA_BASE + u64::from(generation) * ARENA_STRIDE;
    let attach = || {
        let mut child = Command::new(&cfg.broker)
            .arg("--socket")
            .arg(&socket)
            .args(["--allow-prefix", &format!("{}/dev", cfg.root)])
            .args(["--arena-base", &format!("{base:#x}")])
            .env_remove("LD_PRELOAD")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", cfg.broker))?;
        if let Some(cpu) = cfg.broker_cpu {
            // SAFETY: `set` is a zeroed CPU set this block owns; the pid is our child's.
            unsafe {
                let mut set: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_SET(cpu, &mut set);
                libc::sched_setaffinity(child.id() as libc::pid_t, size_of_val(&set), &set);
            }
        }
        let mut ready = String::new();
        let stdout = child.stdout.as_mut().ok_or("broker stdout not piped")?;
        let _ = BufReader::new(stdout).read_line(&mut ready);
        if !ready.starts_with("READY") {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("broker {} did not report ready", cfg.broker));
        }
        match GpuioBrokerTransport::attach_active(&socket) {
            Ok(transport) => Ok((child, transport)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(format!("attach to broker: {e}"))
            }
        }
    };
    let res = attach();
    let _ = std::fs::remove_dir_all(&dir);
    res
}

/// `(minor, gpu_id)` of every card the driver reports, read through the broker.
fn card_ids(
    broker: &GpuioBrokerTransport,
    cfg: &Config,
) -> Result<Vec<(u32, u32)>, PassthroughError> {
    const ENTRY: usize = size_of::<NvIoctlCardInfo>();
    let mut table = vec![0u8; ENTRY * NV_MAX_DEVICES];
    let request = (3 << 30)
        | ((table.len() as u64) << 16)
        | (u64::from(c::NV_IOCTL_MAGIC) << 8)
        | u64::from(c::NV_ESC_CARD_INFO);
    let ctl = broker.open_device(&format!("{}/dev/nvidiactl", cfg.root), libc::O_RDWR as u32)?;
    let res = broker.ioctl(ctl, request, 0, &mut table);
    let _ = broker.close_fd(ctl);
    res?;
    let u32_at =
        |card: &[u8], off: usize| u32::from_le_bytes(card[off..off + 4].try_into().unwrap());
    Ok(table
        .as_chunks::<ENTRY>()
        .0
        .iter()
        .filter(|card| card[offset_of!(NvIoctlCardInfo, valid)] != 0)
        .map(|card| {
            (
                u32_at(card, offset_of!(NvIoctlCardInfo, minor_number)),
                u32_at(card, offset_of!(NvIoctlCardInfo, gpu_id)),
            )
        })
        .collect())
}

fn host_config(gpu: &NvidiaGpu, version: &str, ids: &[(u32, u32)]) -> HostGpuConfig {
    // `dddd:bb:ss.f`
    let mut pci = gpu
        .bus_location
        .split([':', '.'])
        .map(|part| u32::from_str_radix(part, 16).unwrap_or(0));
    let mut next = || pci.next().unwrap_or(0);
    let minor = gpu.device.minor;
    HostGpuConfig {
        host_minor: minor,
        host_gpu_id: ids
            .iter()
            .find(|(m, _)| *m == minor)
            .map_or(NV0000_CTRL_GPU_INVALID_ID, |(_, id)| *id),
        pci_domain: next(),
        pci_bus: next() as u8,
        pci_slot: next() as u8,
        pci_function: next() as u8,
        pci_vendor_id: gpu.pci_vendor_id.unwrap_or(0),
        pci_device_id: gpu.pci_device_id.unwrap_or(0),
        model_name: gpu.model.clone(),
        driver_version: version.to_owned(),
        uuid: gpu.uuid.unwrap_or(GpuUuid([0; 16])),
        total_vram_bytes: 0,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    }
}

impl State {
    fn start() -> Result<Self, String> {
        let cfg = config();
        let root = if cfg.root.is_empty() { "/" } else { &cfg.root };
        let host = host_gpu_inventory(Path::new(root))
            .map_err(|e| format!("inventory under {root}: {e}"))?
            .nvidia
            .ok_or_else(|| format!("no NVIDIA driver under {root}"))?;
        let abi = resolve_abi(&host.driver_version)?;
        let (child, broker) = spawn_broker(cfg)?;
        // The inventory has no `gpu_id`; the driver's card table does.
        let ids = card_ids(&broker, cfg).unwrap_or_else(|e| {
            eprintln!("nv_interpose: NV_ESC_CARD_INFO through the broker: {e}");
            Vec::new()
        });
        let gpus = host
            .gpus
            .iter()
            .filter(|g| !g.excluded)
            .filter(|g| {
                cfg.gpus
                    .as_ref()
                    .is_none_or(|want| want.contains(&g.device.minor))
            })
            .map(|g| host_config(g, &host.driver_version, &ids))
            .collect();
        let proxy =
            NvidiaProxy::with_driver_abi(broker, gpus, CapabilityMask::DEFAULT_COMPUTE, abi);
        Ok(Self {
            proxy,
            abi,
            broker: child,
        })
    }

    fn open_node(&self, node: Node, flags: u32) -> Result<GuestFd, PassthroughError> {
        let root = &config().root;
        let (path, kind, minor) = match node {
            Node::Ctl => (
                format!("{root}/dev/nvidiactl"),
                VirtualDeviceKind::NvidiaCtl,
                255,
            ),
            Node::Uvm => (
                format!("{root}/dev/nvidia-uvm"),
                VirtualDeviceKind::NvidiaUvm,
                0,
            ),
            Node::Gpu(virtual_minor) => {
                let gpu =
                    (self.proxy.assigned_gpus().get(virtual_minor as usize)).ok_or_else(|| {
                        PassthroughError::DeviceNotAssigned(format!("nvidia{virtual_minor}"))
                    })?;
                (
                    format!("{root}{}", gpu.host_device_path()),
                    VirtualDeviceKind::NvidiaGpu { virtual_minor },
                    virtual_minor,
                )
            }
            Node::Other => return Err(PassthroughError::DeviceNotAssigned("other".into())),
        };
        let _gate = self.proxy.gate().enter_operation(false, true)?;
        let caps = self.proxy.capabilities();
        let fd =
            (self.proxy.passthrough()).open_device_node(&path, kind, minor, caps, flags, false)?;
        Ok(fd.guest_fd)
    }

    pub fn ioctl(&self, node: Node, fd: GuestFd, request: u64, arg: u64) -> Result<c_int, c_int> {
        let len = match node {
            Node::Uvm => u32::try_from(request)
                .ok()
                .and_then(|cmd| self.abi.uvm_ioctl(cmd))
                .map(|spec| spec.max_payload as usize),
            _ => Some((request >> 16 & 0x3FFF) as usize),
        };
        let observed = stats::enabled() || config().log.is_some();
        let (sub, nested) = if observed {
            sub_of(node, request, arg)
        } else {
            (0, 0)
        };
        rvisor_warden_gpuio::ring::take_thread_ring_ns();
        let t0 = Instant::now();
        let res = match len {
            Some(len) => std::panic::catch_unwind(|| {
                self.proxy.ioctl_with_fds(
                    IoctlCaller::Guest,
                    fd,
                    request,
                    arg,
                    len,
                    &SelfMemory(Some(self.proxy.passthrough().broker())),
                    &|n: i32| Some(guest(entry(n))).filter(|g| g.0 != 0),
                )
            })
            .unwrap_or_else(|_| Err(PassthroughError::InvalidArgument("proxy panicked".into()))),
            None => Err(PassthroughError::IoctlDenied {
                request,
                required: CapabilityMask::NONE,
            }),
        };
        let ns = t0.elapsed().as_nanos() as u64;
        stats::record(
            node,
            request,
            sub,
            ns,
            rvisor_warden_gpuio::ring::take_thread_ring_ns(),
        );
        let out = match &res {
            Ok(ret) if *ret >= 0 => Ok(*ret),
            Ok(ret) => Err(-*ret),
            Err(e) => Err(errno_of(e)),
        };
        let call = || format!("{} {request:#x} sub={sub:#x} nested={nested}", node.name());
        match &res {
            Err(PassthroughError::BrokerErrno { op: "ioctl", errno }) => {
                log(format_args!("errno {} errno={errno}", call()));
            }
            Err(e) => log(format_args!("refused {}: {e}", call())),
            Ok(_) if node == Node::Uvm && request == u64::from(c::UVM_PAGEABLE_MEM_ACCESS) => {
                let mut out = [0u8; 8];
                let _ = SelfMemory(None).read_bytes(arg, &mut out);
                let status = u32::from_le_bytes(out[4..].try_into().unwrap());
                log(format_args!(
                    "ok {} pageableMemAccess={} status={status:#x}",
                    call(),
                    out[0]
                ));
            }
            Ok(ret) if config().log_all => log(format_args!("ok {} ret={ret} ns={ns}", call())),
            Ok(_) => {}
        }
        out
    }

    /// What a handler pinning `[addr, addr + len)` gets from guest memory.
    pub fn back(&self, addr: u64, len: u64, write: bool) -> Result<GuestPin, c_int> {
        let memory = SelfMemory(Some(self.proxy.passthrough().broker()));
        memory
            .pin_backing(addr, len, write)
            .map_err(|e| errno_of(&e))
    }

    /// `D <frontend|control|alloc|uvm> <number> count=N` per call the proxy refused.
    pub fn denied_lines(&self) -> String {
        let mut out = String::new();
        for (call, n) in self.proxy.denied_calls() {
            let (kind, nr) = match call {
                DeniedCall::Frontend(nr) => ("frontend", nr),
                DeniedCall::Control(nr) => ("control", nr),
                DeniedCall::Alloc(nr) => ("alloc", nr),
                DeniedCall::Uvm(nr) => ("uvm", nr),
                DeniedCall::Other => ("other", 0),
            };
            out += &format!("D {kind} {nr:#x} count={n}\n");
        }
        out
    }

    /// The broker's descriptor behind `fd`, duplicated into this process for one `mmap`.
    pub fn export(&self, fd: GuestFd) -> Result<OwnedFd, c_int> {
        let pt = self.proxy.passthrough();
        let host = pt.lookup_fd(fd).ok_or(libc::EBADF)?;
        (pt.broker().export_owned_fd(host.broker_fd)).map_err(|e| {
            log(format_args!("refused mmap: export: {e}"));
            errno_of(&e)
        })
    }

    /// Latched readiness of descriptor number `fd`; the broker watches it from the first call.
    pub fn poll(&self, fd: c_int, e: u32) -> i16 {
        let pt = self.proxy.passthrough();
        if e & ARMED == 0 {
            if let Err(err) = pt.arm_poll(guest(e), POLL_EVENTS) {
                log(format_args!("refused poll: arm: {err}"));
                return libc::POLLERR;
            }
            FDS[fd as usize].fetch_or(ARMED, Relaxed);
        }
        match pt.take_poll_latch(guest(e)) {
            Ok(bits) => bits as i16,
            Err(_) => libc::POLLERR,
        }
    }
}

/// RM control command or allocation class of a frontend call and the size of its nested
/// parameters, for the statistics and the log.
fn sub_of(node: Node, request: u64, arg: u64) -> (u32, u32) {
    const HEAD: usize = size_of::<Nvos64Parameters>();
    let size = (request >> 16 & 0x3FFF) as usize;
    let (sub, nested) = match (node, (request & 0xFF) as u32, size) {
        (Node::Uvm, ..) => return (0, 0),
        (_, c::NV_ESC_RM_CONTROL, _) => (
            offset_of!(Nvos54Parameters, cmd),
            offset_of!(Nvos54Parameters, params_size),
        ),
        (_, c::NV_ESC_RM_ALLOC, HEAD) => (
            offset_of!(Nvos64Parameters, h_class),
            offset_of!(Nvos64Parameters, params_size),
        ),
        (_, c::NV_ESC_RM_ALLOC, _) => (
            offset_of!(Nvos21Parameters, h_class),
            offset_of!(Nvos21Parameters, params_size),
        ),
        _ => return (0, 0),
    };
    let mut head = [0u8; HEAD];
    if size < nested + 4
        || SelfMemory(None)
            .read_bytes(arg, &mut head[..size.min(HEAD)])
            .is_err()
    {
        return (0, 0);
    }
    let word = |off: usize| u32::from_le_bytes(head[off..off + 4].try_into().unwrap());
    (word(sub), word(nested))
}

/// A device ioctl issued for real in pass-through mode.
pub fn note_pass_ioctl(node: Node, request: u64, arg: u64, took: std::time::Duration) {
    if stats::enabled() {
        let (sub, _) = sub_of(node, request, arg);
        stats::record(node, request, sub, took.as_nanos() as u64, 0);
    }
}

/// Opens `node` in the proxy and returns an `O_PATH` placeholder for it; in pass-through
/// mode opens it for real and marks it.
pub fn open(
    node: Node,
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    mode: libc::mode_t,
) -> Result<c_int, c_int> {
    let _table = TABLE.lock();
    if passthrough() {
        init_once();
        let fd = real_openat(dirfd, path, flags, mode);
        if fd < 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        if let Some(slot) = usize::try_from(fd).ok().and_then(|i| FDS.get(i)) {
            slot.store(node.bits() << 28 | PASS, Relaxed);
        }
        return Ok(fd);
    }
    let st = ensure()?;
    let t0 = Instant::now();
    let fd = st
        .open_node(node, (flags & libc::O_ACCMODE) as u32)
        .map_err(|e| match e {
            PassthroughError::DeviceNotAssigned(_) => libc::ENOENT,
            e => errno_of(&e),
        })?;
    let placeholder = real_openat(
        libc::AT_FDCWD,
        path,
        libc::O_PATH | flags & libc::O_CLOEXEC,
        0,
    );
    let Some(slot) = usize::try_from(placeholder).ok().and_then(|i| FDS.get(i)) else {
        let errno = if placeholder < 0 {
            std::io::Error::last_os_error().raw_os_error()
        } else {
            None
        };
        let _ = st.proxy.close_fd(fd);
        if placeholder >= 0 {
            real_close(placeholder);
        }
        return Err(errno.unwrap_or(libc::EMFILE));
    };
    slot.store(fd.0 | node.bits() << 28, Relaxed);
    let status = libc::O_ACCMODE | libc::O_NONBLOCK | libc::O_APPEND;
    FLAGS[placeholder as usize].store((flags & status) as u32, Relaxed);
    stats::note_open(t0.elapsed());
    Ok(placeholder)
}

fn release_locked(fd: c_int) {
    let Some(slot) = usize::try_from(fd).ok().and_then(|i| FDS.get(i)) else {
        return;
    };
    let e = slot.swap(0, Relaxed) & GUEST_MASK;
    if e != 0
        && !FDS.iter().any(|o| o.load(Relaxed) & GUEST_MASK == e)
        && let Some(st) = get()
    {
        let _ = st.proxy.close_fd(GuestFd(e));
    }
}

/// Descriptor number `fd` no longer names a device; its last name closes the proxy's open.
pub fn release(fd: c_int) {
    let _table = TABLE.lock();
    release_locked(fd);
}

/// `new` now names what `old` names (after `dup*`).
pub fn alias(old: c_int, new: c_int) {
    if new < 0 || new == old || (entry(old) == 0 && entry(new) == 0) {
        return;
    }
    let _table = TABLE.lock();
    release_locked(new);
    let e = entry(old);
    if e != 0 {
        match usize::try_from(new).ok().and_then(|i| FDS.get(i)) {
            Some(slot) => {
                slot.store(e, Relaxed);
                FLAGS[new as usize].store(FLAGS[old as usize].load(Relaxed), Relaxed);
            }
            None => log(format_args!(
                "descriptor {new} is beyond the table: not a device"
            )),
        }
    }
}

/// This process as guest memory: a bad address is `EFAULT`, never a fault here. With the
/// broker, a range can be given region backing (see `standin`).
struct SelfMemory<'a>(Option<&'a GpuioBrokerTransport>);

fn copy(addr: u64, local: *mut u8, len: usize, write: bool) -> Result<(), PassthroughError> {
    if len == 0 {
        return Ok(());
    }
    let t0 = stats::enabled().then(Instant::now);
    let ours = libc::iovec {
        iov_base: local.cast(),
        iov_len: len,
    };
    let theirs = libc::iovec {
        iov_base: addr as *mut libc::c_void,
        iov_len: len,
    };
    let pid = PID.load(Relaxed);
    // SAFETY: `ours` is a live buffer of `len` bytes; the kernel validates `theirs`.
    let n = unsafe {
        if write {
            libc::process_vm_writev(pid, &ours, 1, &theirs, 1, 0)
        } else {
            libc::process_vm_readv(pid, &ours, 1, &theirs, 1, 0)
        }
    };
    if let Some(t0) = t0 {
        stats::note_copy(t0.elapsed());
    }
    if n == len as isize {
        Ok(())
    } else {
        Err(PassthroughError::GuestMemoryFault { addr, len })
    }
}

impl GuestMemory for SelfMemory<'_> {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<(), PassthroughError> {
        copy(addr, buf.as_mut_ptr(), buf.len(), false)
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
        copy(addr, data.as_ptr().cast_mut(), data.len(), true)
    }

    /// The stand-in region outlives every pin on it (it stays for the process's life), so
    /// releasing a pin has nothing to undo.
    fn pin_backing(&self, addr: u64, len: u64, write: bool) -> Result<GuestPin, PassthroughError> {
        let broker = self.0.ok_or_else(|| {
            PassthroughError::InvalidArgument("no broker for region backing".into())
        })?;
        let extent = crate::standin::backing(broker, addr, len, write)?;
        Ok(GuestPin::new(extent, AddressSpaceId(0), || {}))
    }
}

/// The errno a guest sees for a proxy error; refused calls are `EINVAL`, as in gVisor's nvproxy.
fn errno_of(err: &PassthroughError) -> c_int {
    match err {
        PassthroughError::GuestMemoryFault { .. } => libc::EFAULT,
        PassthroughError::ArenaExhausted { .. } => libc::ENOMEM,
        PassthroughError::UnknownGuestFd(_) | PassthroughError::UnknownBrokerFd(_) => libc::EBADF,
        PassthroughError::DeviceNotAssigned(_) => libc::ENXIO,
        PassthroughError::BrokerErrno { errno, .. } if *errno > 0 => *errno,
        PassthroughError::StandbyRoleViolation(_)
        | PassthroughError::BrokerNotActive(_)
        | PassthroughError::Fenced
        | PassthroughError::DrainTimedOut { .. } => libc::EIO,
        _ => libc::EINVAL,
    }
}
