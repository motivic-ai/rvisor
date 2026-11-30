//! The proxy, its broker child and the descriptor table behind the hooks.

use std::cell::UnsafeCell;
use std::ffi::{CString, OsStr, c_char, c_int};
use std::fmt;
use std::io::Write;
use std::mem::{offset_of, size_of};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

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
    broker_pid: libc::pid_t,
    /// Read end of the broker's stdout pipe; stays open for the broker's lifetime so
    /// `at_exit` can tell whether `broker_pid` is still live and wait for its teardown.
    broker_pipe: OwnedFd,
}

/// True in a `vfork` or `CLONE_VM` child, which shares memory with the parent without
/// running `pthread_atfork`. Such a child must not touch the parent's `FDS` or broker.
pub fn is_foreign_process() -> bool {
    let pid = PID.load(Relaxed);
    // SAFETY: plain system call.
    pid != 0 && unsafe { libc::getpid() } != pid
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

/// Ends `broker_pid` if its stdout pipe is still open (guaranteeing `broker_pid` has not
/// been reused) and waits for its teardown to complete.
fn stop_broker(broker_pid: libc::pid_t, pipe: &OwnedFd) {
    let mut pfd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLHUP,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid single-element `pollfd`.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    if rc > 0 && pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return;
    }
    // SAFETY: `pipe` is still open so `broker_pid` is our live broker process.
    unsafe {
        libc::kill(broker_pid, libc::SIGKILL);
    }
    // Drain until EOF (the kernel closes the broker's write end in `exit_files`).
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `buf` is a live stack buffer and `pipe` is an owned descriptor.
        let n = unsafe { libc::read(pipe.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n == 0 || (n < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR))
        {
            break;
        }
    }
    // Wait briefly until init/subreaper finishes reaping so all device fds are closed.
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        // SAFETY: signal 0 only checks liveness.
        if unsafe { libc::kill(broker_pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Writes the statistics, then ends the broker and waits for it: its descriptors are the
/// process's device files, and their release (the driver's teardown) belongs to this
/// process's lifetime as it does natively.
extern "C" fn at_exit() {
    stats::write();
    if let Some(st) = get() {
        stop_broker(st.broker_pid, &st.broker_pipe);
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

fn resolve_broker_path(broker: &str) -> Result<PathBuf, String> {
    let p = Path::new(broker);
    if broker.contains('/') {
        return Ok(p.to_path_buf());
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(broker);
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    Err(format!("broker `{broker}` not found in PATH"))
}

fn pipe_cloexec() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [-1 as c_int; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe2`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe2: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: `pipe2` succeeded and returned two freshly owned descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn read_line_timeout(fd: c_int, timeout_ms: c_int) -> String {
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(0) as u64);
    while out.len() < 256 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid single-element `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(1000) as c_int) };
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }
        let mut b = 0u8;
        // SAFETY: `b` is a live 1-byte buffer.
        let n = unsafe { libc::read(fd, (&mut b as *mut u8).cast(), 1) };
        if n <= 0 {
            break;
        }
        out.push(b);
        if b == b'\n' {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Spawns the broker via double-fork so it is never a direct child of the interposed process
/// (`wait(NULL)` / `SIGCHLD` never see it). CPU pinning is applied in the intermediate child
/// before `execve` so all broker worker threads inherit the affinity mask without racing.
fn spawn_broker(cfg: &Config) -> Result<(libc::pid_t, OwnedFd, GpuioBrokerTransport), String> {
    let generation = GENERATION.load(Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "rvisor-nv-interpose-{}-{generation}",
        PID.load(Relaxed)
    ));
    std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let socket = dir.join("broker.sock");
    let base = ARENA_BASE + u64::from(generation) * ARENA_STRIDE;
    let attach = || {
        let exe = resolve_broker_path(&cfg.broker)?;
        let c_exe =
            CString::new(exe.as_os_str().as_bytes()).map_err(|e| format!("broker path: {e}"))?;
        let argv_owned = [
            c_exe.clone(),
            CString::new("--socket").unwrap(),
            CString::new(socket.as_os_str().as_bytes()).map_err(|e| format!("socket path: {e}"))?,
            CString::new("--allow-prefix").unwrap(),
            CString::new(format!("{}/dev", cfg.root)).map_err(|e| format!("allow-prefix: {e}"))?,
            CString::new("--arena-base").unwrap(),
            CString::new(format!("{base:#x}")).unwrap(),
        ];
        let mut argv_ptrs: Vec<*const c_char> = argv_owned.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        let env_owned: Vec<CString> = std::env::vars_os()
            .filter(|(k, _)| k != OsStr::new("LD_PRELOAD"))
            .filter_map(|(k, v)| {
                let mut bytes = k.as_bytes().to_vec();
                bytes.push(b'=');
                bytes.extend_from_slice(v.as_bytes());
                CString::new(bytes).ok()
            })
            .collect();
        let mut env_ptrs: Vec<*const c_char> = env_owned.iter().map(|s| s.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());

        let (ready_r, ready_w) = pipe_cloexec()?;
        let (pid_r, pid_w) = pipe_cloexec()?;
        let ready_w_fd = ready_w.as_raw_fd();
        let pid_w_fd = pid_w.as_raw_fd();
        let broker_cpu = cfg.broker_cpu;

        // SAFETY: Only async-signal-safe syscalls (`sched_setaffinity`, `fork`, `write`,
        // `open`, `dup2`, `execve`, `_exit`) run between `fork` and `execve`/`_exit`, using
        // pre-allocated `argv_ptrs` and `env_ptrs`.
        let mid = unsafe { libc::fork() };
        if mid < 0 {
            return Err(format!("fork broker: {}", std::io::Error::last_os_error()));
        }
        if mid == 0 {
            if let Some(cpu) = broker_cpu
                && cpu < libc::CPU_SETSIZE as usize
            {
                // SAFETY: zeroed cpu_set_t, pid 0 sets affinity of this process before exec.
                unsafe {
                    let mut set: libc::cpu_set_t = std::mem::zeroed();
                    libc::CPU_SET(cpu, &mut set);
                    libc::sched_setaffinity(0, size_of_val(&set), &set);
                }
            }
            // SAFETY: second fork reparents the broker away from the interposed process.
            let gc = unsafe { libc::fork() };
            if gc < 0 {
                // SAFETY: immediate exit of intermediate child.
                unsafe { libc::_exit(127) };
            }
            if gc == 0 {
                // SAFETY: raw syscalls wire stdin to /dev/null and stdout to ready_w without
                // invoking any interposed libc hook or lazy `dlsym`, then `execve`.
                unsafe {
                    let devnull = libc::syscall(
                        libc::SYS_openat,
                        libc::AT_FDCWD,
                        c"/dev/null".as_ptr(),
                        libc::O_RDONLY,
                        0,
                    ) as c_int;
                    if devnull >= 0 {
                        if devnull != 0 {
                            let _ = libc::syscall(libc::SYS_dup3, devnull, 0, 0);
                        }
                        if devnull > 2 {
                            let _ = libc::syscall(libc::SYS_close, devnull);
                        }
                    }
                    if ready_w_fd == 1 {
                        let _ = libc::syscall(libc::SYS_fcntl, 1, libc::F_SETFD, 0);
                    } else {
                        let _ = libc::syscall(libc::SYS_dup3, ready_w_fd, 1, 0);
                    }
                    libc::execve(c_exe.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
                    libc::_exit(127);
                }
            }
            let pid_bytes = gc.to_ne_bytes();
            // SAFETY: report grandchild PID to parent and exit immediately.
            unsafe {
                let _ = libc::write(pid_w_fd, pid_bytes.as_ptr().cast(), pid_bytes.len());
                libc::_exit(0);
            }
        }
        drop(ready_w);
        drop(pid_w);

        let mut status: c_int = 0;
        // SAFETY: reap intermediate child immediately.
        unsafe {
            while libc::waitpid(mid, &mut status, 0) < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {}
        }

        let mut pid_bytes = [0u8; size_of::<libc::pid_t>()];
        let mut got = 0usize;
        while got < pid_bytes.len() {
            // SAFETY: reading from owned pipe fd into live stack array.
            let n = unsafe {
                libc::read(
                    pid_r.as_raw_fd(),
                    pid_bytes[got..].as_mut_ptr().cast(),
                    pid_bytes.len() - got,
                )
            };
            if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if n <= 0 {
                break;
            }
            got += n as usize;
        }
        drop(pid_r);
        if got != pid_bytes.len() {
            return Err(format!("broker {} failed to start", cfg.broker));
        }
        let broker_pid = libc::pid_t::from_ne_bytes(pid_bytes);

        let ready = read_line_timeout(ready_r.as_raw_fd(), 15_000);
        if !ready.starts_with("READY") {
            stop_broker(broker_pid, &ready_r);
            return Err(format!("broker {} did not report ready", cfg.broker));
        }
        match GpuioBrokerTransport::attach_active(&socket) {
            Ok(transport) => Ok((broker_pid, ready_r, transport)),
            Err(e) => {
                stop_broker(broker_pid, &ready_r);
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
        let (broker_pid, broker_pipe, broker) = spawn_broker(cfg)?;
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
            broker_pid,
            broker_pipe,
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
        let stats_on = stats::enabled();
        let observed = stats_on || config().log.is_some();
        let (sub, nested) = if observed {
            sub_of(node, request, arg)
        } else {
            (0, 0)
        };
        if stats_on {
            rvisor_warden_gpuio::ring::set_thread_ring_timing(true);
            rvisor_warden_gpuio::ring::take_thread_ring_ns();
        }
        let t0 = Instant::now();
        let res = match len {
            Some(len) => std::panic::catch_unwind(|| {
                self.proxy.ioctl_with_fds(
                    IoctlCaller::Guest,
                    fd,
                    request,
                    arg,
                    len,
                    &SelfMemory {
                        broker: Some(self.proxy.passthrough().broker()),
                        count_copy: true,
                    },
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
        let ring_ns = if stats_on {
            rvisor_warden_gpuio::ring::take_thread_ring_ns()
        } else {
            0
        };
        stats::record(node, request, sub, ns, ring_ns);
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
                let _ = SelfMemory {
                    broker: None,
                    count_copy: false,
                }
                .read_bytes(arg, &mut out);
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
        let memory = SelfMemory {
            broker: Some(self.proxy.passthrough().broker()),
            count_copy: true,
        };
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
        || (SelfMemory {
            broker: None,
            count_copy: false,
        })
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
    if new < 0 || new == old || (entry(old) == 0 && entry(new) == 0) || is_foreign_process() {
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
struct SelfMemory<'a> {
    broker: Option<&'a GpuioBrokerTransport>,
    /// True for proxy-issued guest-memory copies (counted in `X copy`); false for
    /// statistics-only helper reads (`sub_of`, log inspection).
    count_copy: bool,
}

fn copy(
    addr: u64,
    local: *mut u8,
    len: usize,
    write: bool,
    count_copy: bool,
) -> Result<(), PassthroughError> {
    if len == 0 {
        return Ok(());
    }
    let t0 = (count_copy && stats::enabled()).then(Instant::now);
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
        copy(addr, buf.as_mut_ptr(), buf.len(), false, self.count_copy)
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<(), PassthroughError> {
        copy(
            addr,
            data.as_ptr().cast_mut(),
            data.len(),
            true,
            self.count_copy,
        )
    }

    /// The stand-in region outlives every pin on it (it stays for the process's life), so
    /// releasing a pin has nothing to undo.
    fn pin_backing(&self, addr: u64, len: u64, write: bool) -> Result<GuestPin, PassthroughError> {
        let broker = self.broker.ok_or_else(|| {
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
