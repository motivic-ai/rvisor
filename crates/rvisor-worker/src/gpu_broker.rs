#![forbid(unsafe_code)]

//! Confined, unprivileged `rvisor-warden-gpuio` broker lifecycle management (Issue `#331`).
//!
//! For each GPU-enabled sandbox:
//! 1. Reads host GPU inventory via [`rvisor_warden_gpu::inventory::host_gpu_inventory`].
//! 2. Refuses placement if `broker_uid == 0` (root can escape the device cgroup or detach the
//!    BPF program), if `slots` is empty, or if any requested GPU appears in `inventory.gpu_errors`.
//! 3. Computes the exact character device allowlist (`DeviceRule::char(major, minor,
//!    ACCESS_READ | ACCESS_WRITE)`) from `inventory.nvidia.broker_nodes(slots)` (or falls back to
//!    WSL2's `/dev/dxg` when NVIDIA is absent).
//! 4. Creates a dedicated device cgroup (`gpuio-<shard>-<seq>`) under `cgroup_parent` and refuses
//!    placement if cgroup creation fails.
//! 5. Spawns `rvisor-worker --personality gpuio` under the non-root `broker_uid`/`broker_gid`
//!    confined inside that device cgroup and waits for its `READY` line before returning.
//! 6. Atomically persists the broker's `(job_id, cgroup_path, socket_path, pid)` under
//!    `state_dir` so job cleanup and post-restart orphan reconciliation can always `adopt -> kill
//!    -> reap -> remove` the cgroup and remove stale sockets.
//! 7. Builds [`WardenGpuFlags`] matching `rvisor-warden`'s exact `#489` CLI contract
//!    (`--gpu-broker`, `--nvidia-driver`, repeatable `--nvidia-gpu`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_warden_gpu::abi::{DriverAbi, DriverSupportStatus, DriverVersion};
use rvisor_warden_gpu::inventory::{DeviceNode, NvidiaGpu, NvidiaHost, host_gpu_inventory};
use rvisor_warden_gpu::scrub::GpuSlotKey;

#[cfg(target_os = "linux")]
pub use rvisor_warden_gpuio::devcgroup::{
    ACCESS_MKNOD, ACCESS_READ, ACCESS_WRITE, DeviceCgroup, DeviceRule,
};

#[cfg(not(target_os = "linux"))]
pub const ACCESS_MKNOD: u32 = 1;
#[cfg(not(target_os = "linux"))]
pub const ACCESS_READ: u32 = 2;
#[cfg(not(target_os = "linux"))]
pub const ACCESS_WRITE: u32 = 4;

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeviceRule {
    pub major: Option<u32>,
    pub minor: Option<u32>,
    pub access: u32,
}

#[cfg(not(target_os = "linux"))]
impl DeviceRule {
    pub const fn char(major: u32, minor: u32, access: u32) -> Self {
        Self {
            major: Some(major),
            minor: Some(minor),
            access,
        }
    }
}

const BROKER_RECORD_HEADER: &str = "rvisor-gpu-broker-v1";
static TMP_RECORD_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Default timeout waiting for a newly spawned `gpuio` broker to emit its `READY` line.
pub const DEFAULT_BROKER_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Active device cgroup handle confining one `gpuio` broker process.
pub trait DeviceCgroupHandle: fmt::Debug + Send + Sync {
    /// Filesystem path of this cgroup v2 directory.
    fn path(&self) -> &Path;

    /// Configure `cmd` so its child joins this cgroup before `exec`.
    fn confine(&self, cmd: &mut Command) -> io::Result<()>;

    /// SIGKILL every process in the cgroup (`cgroup.kill`).
    fn kill(&self) -> io::Result<()>;

    /// Remove the cgroup directory.
    fn remove(self: Box<Self>) -> io::Result<()>;

    /// Release ownership without removing the cgroup directory so it can outlive this handle.
    fn into_path(self: Box<Self>) -> PathBuf;
}

/// Pluggable factory for creating and adopting device cgroups.
///
/// Production code uses [`LinuxDeviceCgroupFactory`] backed by
/// `rvisor_warden_gpuio::devcgroup::DeviceCgroup`; tests without root/BPF can inject a mock
/// implementation to verify exact [`DeviceRule`] allowlists, confinement, persistence, and
/// `adopt -> kill -> remove` teardown.
pub trait DeviceCgroupFactory: fmt::Debug + Send + Sync {
    /// Create `parent/name` with the given character device allowlist `rules`.
    fn create(
        &self,
        parent: &Path,
        name: &str,
        rules: &[DeviceRule],
    ) -> io::Result<Box<dyn DeviceCgroupHandle>>;

    /// Adopt an existing cgroup directory by path for cleanup or orphan reconciliation.
    fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle>;
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct LinuxDeviceCgroupHandle(DeviceCgroup);

#[cfg(target_os = "linux")]
impl DeviceCgroupHandle for LinuxDeviceCgroupHandle {
    fn path(&self) -> &Path {
        self.0.path()
    }

    fn confine(&self, cmd: &mut Command) -> io::Result<()> {
        self.0.confine(cmd)
    }

    fn kill(&self) -> io::Result<()> {
        self.0.kill()
    }

    fn remove(self: Box<Self>) -> io::Result<()> {
        self.0.remove()
    }

    fn into_path(self: Box<Self>) -> PathBuf {
        self.0.into_path()
    }
}

/// Production [`DeviceCgroupFactory`] backed by Linux cgroup v2 + `BPF_PROG_TYPE_CGROUP_DEVICE`.
#[derive(Copy, Clone, Debug, Default)]
pub struct LinuxDeviceCgroupFactory;

impl DeviceCgroupFactory for LinuxDeviceCgroupFactory {
    #[cfg(target_os = "linux")]
    fn create(
        &self,
        parent: &Path,
        name: &str,
        rules: &[DeviceRule],
    ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
        let cg = DeviceCgroup::create(parent, name, rules)?;
        Ok(Box::new(LinuxDeviceCgroupHandle(cg)))
    }

    #[cfg(not(target_os = "linux"))]
    fn create(
        &self,
        _parent: &Path,
        _name: &str,
        _rules: &[DeviceRule],
    ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "device cgroup confinement requires Linux",
        ))
    }

    #[cfg(target_os = "linux")]
    fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
        Box::new(LinuxDeviceCgroupHandle(DeviceCgroup::adopt(path)))
    }

    #[cfg(not(target_os = "linux"))]
    fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
        #[derive(Debug)]
        struct UnsupportedHandle(PathBuf);

        impl DeviceCgroupHandle for UnsupportedHandle {
            fn path(&self) -> &Path {
                &self.0
            }
            fn confine(&self, _cmd: &mut Command) -> io::Result<()> {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "device cgroup confinement requires Linux",
                ))
            }
            fn kill(&self) -> io::Result<()> {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "device cgroup confinement requires Linux",
                ))
            }
            fn remove(self: Box<Self>) -> io::Result<()> {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "device cgroup confinement requires Linux",
                ))
            }
            fn into_path(self: Box<Self>) -> PathBuf {
                self.0
            }
        }

        Box::new(UnsupportedHandle(path))
    }
}

/// Configuration for [`GpuBrokerManager`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuBrokerConfig {
    /// Filesystem root for procfs/sysfs/`/dev` inventory probing (default `"/"`).
    pub sysfs_root: PathBuf,
    /// Parent cgroup v2 directory under which per-job broker cgroups are created.
    pub cgroup_parent: PathBuf,
    /// Directory where active broker records and Unix sockets are stored.
    pub state_dir: PathBuf,
    /// Executable invoked with `--personality gpuio --socket <path> --job-id <shard:seq>`.
    pub broker_binary: PathBuf,
    /// Non-root UID the broker process runs as. UID `0` is strictly refused.
    pub broker_uid: u32,
    /// Non-root GID the broker process runs as.
    pub broker_gid: u32,
    /// Maximum time to wait for the broker's `READY` line after `spawn()`.
    pub ready_timeout: Duration,
}

impl GpuBrokerConfig {
    /// Create a configuration with `sysfs_root = "/"` and [`DEFAULT_BROKER_READY_TIMEOUT`].
    pub fn new(
        cgroup_parent: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        broker_binary: impl Into<PathBuf>,
        broker_uid: u32,
        broker_gid: u32,
    ) -> Self {
        Self {
            sysfs_root: PathBuf::from("/"),
            cgroup_parent: cgroup_parent.into(),
            state_dir: state_dir.into(),
            broker_binary: broker_binary.into(),
            broker_uid,
            broker_gid,
            ready_timeout: DEFAULT_BROKER_READY_TIMEOUT,
        }
    }
}

/// Exact GPU CLI flags passed to `rvisor-warden` (`#489`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WardenGpuFlags {
    /// `--gpu-broker <socket>`
    pub broker_socket: PathBuf,
    /// `--nvidia-driver <abi_profile_version>` (e.g. `580.196.11`), `None` for `/dev/dxg`.
    pub nvidia_driver: Option<String>,
    /// Repeatable `--nvidia-gpu minor=...,id=...,uuid=...,pci=...[,pci-id=...][,vram=...][,model=...]`
    pub nvidia_gpus: Vec<String>,
    /// Optional `--nvidia-dev-dir <dir>` when non-default.
    pub nvidia_dev_dir: Option<PathBuf>,
    /// Optional repeatable `--dxg-adapter <high:low>`.
    pub dxg_adapters: Vec<String>,
}

impl WardenGpuFlags {
    /// Render flags as an argument vector suitable for passing to `rvisor-warden`.
    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec![
            "--gpu-broker".to_owned(),
            self.broker_socket.to_string_lossy().into_owned(),
        ];
        if let Some(ref driver) = self.nvidia_driver {
            args.push("--nvidia-driver".to_owned());
            args.push(driver.clone());
        }
        for spec in &self.nvidia_gpus {
            args.push("--nvidia-gpu".to_owned());
            args.push(spec.clone());
        }
        if let Some(ref dev_dir) = self.nvidia_dev_dir
            && dev_dir != Path::new("/dev")
        {
            args.push("--nvidia-dev-dir".to_owned());
            args.push(dev_dir.to_string_lossy().into_owned());
        }
        for adapter in &self.dxg_adapters {
            args.push("--dxg-adapter".to_owned());
            args.push(adapter.clone());
        }
        args
    }
}

/// Durable on-disk record of a live confined broker under `state_dir`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistedGpuBrokerRecord {
    pub job_id: JobId,
    pub cgroup_path: PathBuf,
    pub socket_path: PathBuf,
    pub pid: u32,
}

/// Handle returned after a confined `gpuio` broker starts and reports `READY`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GpuBrokerHandle {
    pub job_id: JobId,
    pub pid: u32,
    pub cgroup_path: PathBuf,
    pub socket_path: PathBuf,
    pub device_rules: Vec<DeviceRule>,
    pub warden_flags: WardenGpuFlags,
}

/// Result of cleaning up one orphaned broker record during worker restart reconciliation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrphanCleanupOutcome {
    pub job_id: JobId,
    pub cgroup_path: PathBuf,
    pub socket_path: PathBuf,
    pub error: Option<String>,
}

/// Errors returned by [`GpuBrokerManager`].
#[derive(Debug)]
pub enum GpuBrokerError {
    EmptySlots,
    RootUidRefused,
    InventoryRead(io::Error),
    NoGpuBackend,
    GpuInErrorState {
        detail: String,
    },
    UnsupportedDriverVersion {
        version: String,
        reason: String,
    },
    MissingGpuMetadata {
        minor: u32,
        field: &'static str,
    },
    BrokerNodes(io::Error),
    DeviceCgroupCreate {
        cgroup_name: String,
        source: io::Error,
    },
    DeviceCgroupConfine {
        cgroup_path: PathBuf,
        source: io::Error,
    },
    SpawnFailed(io::Error),
    BrokerExitedBeforeReady {
        status: Option<i32>,
        stderr: String,
    },
    BrokerReadyTimeout {
        timeout: Duration,
        stderr: String,
    },
    StatePersistence(io::Error),
    CleanupFailed {
        job_id: JobId,
        detail: String,
    },
}

impl fmt::Display for GpuBrokerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySlots => write!(f, "cannot spawn gpuio broker with empty GPU slot list"),
            Self::RootUidRefused => write!(
                f,
                "refusing to spawn gpuio broker as uid 0 (root): a root broker can leave the device cgroup or detach the BPF program"
            ),
            Self::InventoryRead(err) => write!(f, "failed to read host GPU inventory: {err}"),
            Self::NoGpuBackend => write!(
                f,
                "host GPU inventory has neither NVIDIA GPUs nor WSL2 /dev/dxg"
            ),
            Self::GpuInErrorState { detail } => {
                write!(f, "requested GPU is not assignable (gpu_errors): {detail}")
            }
            Self::UnsupportedDriverVersion { version, reason } => {
                write!(
                    f,
                    "unsupported host NVIDIA driver version `{version}`: {reason}"
                )
            }
            Self::MissingGpuMetadata { minor, field } => {
                write!(
                    f,
                    "GPU minor {minor} is missing required `{field}` metadata"
                )
            }
            Self::BrokerNodes(err) => write!(f, "failed to resolve GPU broker device nodes: {err}"),
            Self::DeviceCgroupCreate {
                cgroup_name,
                source,
            } => write!(
                f,
                "failed to create device cgroup `{cgroup_name}`: {source}"
            ),
            Self::DeviceCgroupConfine {
                cgroup_path,
                source,
            } => write!(
                f,
                "failed to confine broker to device cgroup {}: {source}",
                cgroup_path.display()
            ),
            Self::SpawnFailed(err) => write!(f, "failed to spawn gpuio broker: {err}"),
            Self::BrokerExitedBeforeReady { status, stderr } => write!(
                f,
                "gpuio broker exited before READY (status={status:?}): {stderr}"
            ),
            Self::BrokerReadyTimeout { timeout, stderr } => write!(
                f,
                "gpuio broker did not emit READY within {timeout:?}: {stderr}"
            ),
            Self::StatePersistence(err) => {
                write!(f, "failed to persist gpuio broker state: {err}")
            }
            Self::CleanupFailed { job_id, detail } => {
                write!(f, "gpuio broker cleanup failed for {job_id:?}: {detail}")
            }
        }
    }
}

impl std::error::Error for GpuBrokerError {}

/// Map a host NVIDIA driver version string (from `/proc/driver/nvidia/version`) to a
/// qualified ABI profile version string accepted by `rvisor-warden --nvidia-driver <version>`.
pub fn resolve_nvidia_driver_profile(host_version: &str) -> Result<String, GpuBrokerError> {
    let parsed = DriverVersion::parse(host_version).map_err(|err| {
        GpuBrokerError::UnsupportedDriverVersion {
            version: host_version.to_owned(),
            reason: err.to_string(),
        }
    })?;

    if let Ok(abi) = DriverAbi::for_version(parsed, false) {
        return Ok(abi.version().to_string());
    }

    if let Ok(abi) = DriverAbi::for_version(parsed, true) {
        let profile = abi.profile();
        if let Some(supported) = DriverAbi::version_nodes()
            .iter()
            .find(|n| n.profile == profile && n.status == DriverSupportStatus::Supported)
        {
            return Ok(supported.version.to_string());
        }
    }

    if let Some(supported) = DriverAbi::supported_versions()
        .iter()
        .find(|v| v.major == parsed.major)
    {
        return Ok(supported.to_string());
    }

    Err(GpuBrokerError::UnsupportedDriverVersion {
        version: host_version.to_owned(),
        reason: format!(
            "no qualified ABI profile matches major branch {}",
            parsed.major
        ),
    })
}

fn validate_pci_bus_location(bus: &str) -> bool {
    let Some((domain, rest)) = bus.split_once(':') else {
        return false;
    };
    let Some((bus_part, rest)) = rest.split_once(':') else {
        return false;
    };
    let Some((slot, func)) = rest.split_once('.') else {
        return false;
    };
    u32::from_str_radix(domain, 16).is_ok()
        && u8::from_str_radix(bus_part, 16).is_ok()
        && u8::from_str_radix(slot, 16).is_ok()
        && u8::from_str_radix(func, 16).is_ok()
}

fn format_nvidia_gpu_flag(gpu: &NvidiaGpu, slot: &GpuSlotKey) -> Result<String, GpuBrokerError> {
    if gpu.device.minor >= 255 {
        return Err(GpuBrokerError::MissingGpuMetadata {
            minor: gpu.device.minor,
            field: "minor (< 255)",
        });
    }
    if gpu.bus_location.is_empty() || !validate_pci_bus_location(&gpu.bus_location) {
        return Err(GpuBrokerError::MissingGpuMetadata {
            minor: gpu.device.minor,
            field: "pci",
        });
    }
    let rm_gpu_id = gpu.rm_gpu_id.unwrap_or(gpu.device.minor);
    let uuid = gpu.uuid.unwrap_or(slot.uuid);
    let mut spec = format!(
        "minor={},id={},uuid={},pci={}",
        gpu.device.minor, rm_gpu_id, uuid, gpu.bus_location
    );
    if let (Some(vendor), Some(device)) = (gpu.pci_vendor_id, gpu.pci_device_id)
        && device != 0
    {
        spec.push_str(&format!(",pci-id={vendor:04x}:{device:04x}"));
    }
    if let Some(vram) = gpu.vram_bytes {
        spec.push_str(&format!(",vram={vram}"));
    }
    if !gpu.model.is_empty() {
        let sanitized = gpu.model.replace(',', " ");
        spec.push_str(&format!(",model={sanitized}"));
    }
    Ok(spec)
}

fn device_rules_for_nodes(nodes: &[DeviceNode]) -> Vec<DeviceRule> {
    nodes
        .iter()
        .map(|node| DeviceRule::char(node.major, node.minor, ACCESS_READ | ACCESS_WRITE))
        .collect()
}

fn check_nvidia_gpu_errors(nv: &NvidiaHost, slots: &[GpuSlotKey]) -> Result<(), GpuBrokerError> {
    if nv.gpu_errors.is_empty() {
        return Ok(());
    }
    for slot in slots {
        match nv.gpus.iter().find(|g| g.device.minor == slot.host_minor) {
            Some(gpu) => {
                if let Some(err_entry) = nv
                    .gpu_errors
                    .iter()
                    .find(|e| e.bus_location.eq_ignore_ascii_case(&gpu.bus_location))
                {
                    return Err(GpuBrokerError::GpuInErrorState {
                        detail: format!(
                            "minor {} ({}) listed in gpu_errors: {}",
                            slot.host_minor, err_entry.bus_location, err_entry.error
                        ),
                    });
                }
            }
            None => {
                let summary: Vec<String> = nv
                    .gpu_errors
                    .iter()
                    .map(|e| format!("{}: {}", e.bus_location, e.error))
                    .collect();
                return Err(GpuBrokerError::GpuInErrorState {
                    detail: format!(
                        "minor {} unavailable; host gpu_errors: {}",
                        slot.host_minor,
                        summary.join("; ")
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Manages per-sandbox confined, unprivileged `rvisor-warden-gpuio` broker processes.
pub struct GpuBrokerManager {
    config: GpuBrokerConfig,
    cgroup_factory: Arc<dyn DeviceCgroupFactory>,
    active_children: Mutex<HashMap<JobId, Child>>,
}

impl fmt::Debug for GpuBrokerManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let active_count = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        f.debug_struct("GpuBrokerManager")
            .field("config", &self.config)
            .field("cgroup_factory", &self.cgroup_factory)
            .field("active_children", &active_count)
            .finish()
    }
}

impl GpuBrokerManager {
    /// Create a production manager using [`LinuxDeviceCgroupFactory`].
    pub fn new(config: GpuBrokerConfig) -> Self {
        Self::with_cgroup_factory(config, Arc::new(LinuxDeviceCgroupFactory))
    }

    /// Create a manager with an injected [`DeviceCgroupFactory`] (for testing without root/BPF).
    pub fn with_cgroup_factory(
        config: GpuBrokerConfig,
        cgroup_factory: Arc<dyn DeviceCgroupFactory>,
    ) -> Self {
        Self {
            config,
            cgroup_factory,
            active_children: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &GpuBrokerConfig {
        &self.config
    }

    /// Resolve host GPU inventory, create a per-job device cgroup, spawn an unprivileged
    /// `gpuio` broker inside it, wait for `READY`, persist its state, and return the handle
    /// plus exact `#489` [`WardenGpuFlags`].
    pub fn prepare_and_spawn(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<GpuBrokerHandle, GpuBrokerError> {
        if slots.is_empty() {
            return Err(GpuBrokerError::EmptySlots);
        }
        if self.config.broker_uid == 0 {
            return Err(GpuBrokerError::RootUidRefused);
        }

        let mut inventory =
            host_gpu_inventory(&self.config.sysfs_root).map_err(GpuBrokerError::InventoryRead)?;

        let socket_path = self.socket_path(job_id);
        let (device_nodes, warden_flags) = if let Some(ref mut nv) = inventory.nvidia {
            check_nvidia_gpu_errors(nv, slots)?;
            // Best-effort RM driver enrichment (silently returns Ok(0) when /dev/nvidiactl is absent).
            let _ = nv.populate_driver_details();

            let driver_profile = resolve_nvidia_driver_profile(&nv.driver_version)?;
            let nodes = nv
                .broker_nodes(slots)
                .map_err(GpuBrokerError::BrokerNodes)?;

            let mut seen_minors = HashSet::new();
            let mut nvidia_gpus = Vec::new();
            for slot in slots {
                if !seen_minors.insert(slot.host_minor) {
                    continue;
                }
                let gpu = nv
                    .gpus
                    .iter()
                    .find(|g| g.device.minor == slot.host_minor)
                    .ok_or_else(|| {
                        GpuBrokerError::BrokerNodes(io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("no GPU with minor {}", slot.host_minor),
                        ))
                    })?;
                nvidia_gpus.push(format_nvidia_gpu_flag(gpu, slot)?);
            }

            let flags = WardenGpuFlags {
                broker_socket: socket_path.clone(),
                nvidia_driver: Some(driver_profile),
                nvidia_gpus,
                nvidia_dev_dir: None,
                dxg_adapters: Vec::new(),
            };
            (nodes, flags)
        } else if let Some(dxg_node) = inventory.dxg {
            let flags = WardenGpuFlags {
                broker_socket: socket_path.clone(),
                nvidia_driver: None,
                nvidia_gpus: Vec::new(),
                nvidia_dev_dir: None,
                dxg_adapters: Vec::new(),
            };
            (vec![dxg_node], flags)
        } else {
            return Err(GpuBrokerError::NoGpuBackend);
        };

        let rules = device_rules_for_nodes(&device_nodes);
        let cgroup_name = cgroup_name_for_job(job_id);
        let cg = self
            .cgroup_factory
            .create(&self.config.cgroup_parent, &cgroup_name, &rules)
            .map_err(|source| GpuBrokerError::DeviceCgroupCreate {
                cgroup_name: cgroup_name.clone(),
                source,
            })?;
        let cgroup_path = cg.path().to_path_buf();

        if let Err(err) = fs::create_dir_all(&self.config.state_dir) {
            let _ = cg.remove();
            return Err(GpuBrokerError::StatePersistence(err));
        }
        // Remove any stale socket left over from an earlier attempt with the same JobId.
        let _ = fs::remove_file(&socket_path);

        let mut cmd = Command::new(&self.config.broker_binary);
        cmd.arg("--personality")
            .arg("gpuio")
            .arg("--socket")
            .arg(&socket_path)
            .arg("--job-id")
            .arg(format!("{}:{}", job_id.shard, job_id.sequence))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            cmd.uid(self.config.broker_uid);
            cmd.gid(self.config.broker_gid);
        }

        if let Err(source) = cg.confine(&mut cmd) {
            let _ = cg.remove();
            return Err(GpuBrokerError::DeviceCgroupConfine {
                cgroup_path,
                source,
            });
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let _ = cg.remove();
                return Err(GpuBrokerError::SpawnFailed(err));
            }
        };

        if let Err(err) = wait_for_broker_ready(&mut child, self.config.ready_timeout) {
            let _ = cg.kill();
            let _ = child.kill();
            let _ = child.wait();
            let _ = cg.remove();
            let _ = fs::remove_file(&socket_path);
            return Err(err);
        }

        let pid = child.id();
        let record = PersistedGpuBrokerRecord {
            job_id,
            cgroup_path: cgroup_path.clone(),
            socket_path: socket_path.clone(),
            pid,
        };
        if let Err(err) = self.persist_record(&record) {
            let _ = cg.kill();
            let _ = child.kill();
            let _ = child.wait();
            let _ = cg.remove();
            let _ = fs::remove_file(&socket_path);
            return Err(GpuBrokerError::StatePersistence(err));
        }

        // Release ownership of the DeviceCgroup handle without removing the directory so the
        // cgroup remains active until explicit `cleanup_job` or `reconcile_orphaned_brokers`.
        let persisted_cg_path = cg.into_path();
        self.active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id, child);

        Ok(GpuBrokerHandle {
            job_id,
            pid,
            cgroup_path: persisted_cg_path,
            socket_path,
            device_rules: rules,
            warden_flags,
        })
    }

    /// Tear down the broker and device cgroup for `job_id` (`adopt -> kill -> reap -> remove`)
    /// and remove its socket and persisted record.
    ///
    /// Returns `Ok(true)` if a broker record or active child existed and was cleaned up,
    /// `Ok(false)` if no broker was tracked for `job_id`.
    pub fn cleanup_job(&self, job_id: JobId) -> Result<bool, GpuBrokerError> {
        let child = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
        let record = self
            .load_record(job_id)
            .map_err(GpuBrokerError::StatePersistence)?;

        if child.is_none() && record.is_none() {
            return Ok(false);
        }

        let mut errors = Vec::new();
        if let Some(ref rec) = record {
            let cg = self.cgroup_factory.adopt(rec.cgroup_path.clone());
            if let Err(err) = cg.kill()
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("cgroup.kill {}: {err}", rec.cgroup_path.display()));
            }
            if let Some(mut c) = child {
                let _ = c.kill();
                if let Err(err) = c.wait() {
                    errors.push(format!("reap child pid {}: {err}", rec.pid));
                }
            }
            if let Err(err) = cg.remove()
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!(
                    "cgroup.remove {}: {err}",
                    rec.cgroup_path.display()
                ));
            }
            if let Err(err) = fs::remove_file(&rec.socket_path)
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!(
                    "remove socket {}: {err}",
                    rec.socket_path.display()
                ));
            }
            if let Err(err) = self.remove_record_file(job_id)
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("remove broker record: {err}"));
            }
        } else if let Some(mut c) = child {
            let _ = c.kill();
            if let Err(err) = c.wait() {
                errors.push(format!("reap child: {err}"));
            }
        }

        if errors.is_empty() {
            Ok(true)
        } else {
            let detail = errors.join("; ");
            eprintln!("rvisor-worker: gpuio broker cleanup errors for {job_id:?}: {detail}");
            Err(GpuBrokerError::CleanupFailed { job_id, detail })
        }
    }

    /// Scan persisted broker records under `state_dir` after a worker restart and tear down
    /// every broker whose `JobId` is NOT in `reattached_jobs`.
    pub fn reconcile_orphaned_brokers(
        &self,
        reattached_jobs: &HashSet<JobId>,
    ) -> Vec<OrphanCleanupOutcome> {
        let records = match self.list_persisted_records() {
            Ok(records) => records,
            Err(err) => {
                eprintln!(
                    "rvisor-worker: failed to scan persisted gpuio brokers in {}: {err}",
                    self.config.state_dir.display()
                );
                return Vec::new();
            }
        };

        let mut outcomes = Vec::new();
        for rec in records {
            if reattached_jobs.contains(&rec.job_id) {
                continue;
            }
            let child = self
                .active_children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&rec.job_id);
            let mut errors = Vec::new();
            let cg = self.cgroup_factory.adopt(rec.cgroup_path.clone());
            if let Err(err) = cg.kill()
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("cgroup.kill: {err}"));
            }
            if let Some(mut c) = child {
                let _ = c.kill();
                let _ = c.wait();
            }
            if let Err(err) = cg.remove()
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("cgroup.remove: {err}"));
            }
            if let Err(err) = fs::remove_file(&rec.socket_path)
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("remove socket: {err}"));
            }
            if let Err(err) = self.remove_record_file(rec.job_id)
                && err.kind() != io::ErrorKind::NotFound
            {
                errors.push(format!("remove record: {err}"));
            }
            let error = if errors.is_empty() {
                None
            } else {
                let msg = errors.join("; ");
                eprintln!(
                    "rvisor-worker: orphan gpuio broker cleanup error for {:?}: {msg}",
                    rec.job_id
                );
                Some(msg)
            };
            outcomes.push(OrphanCleanupOutcome {
                job_id: rec.job_id,
                cgroup_path: rec.cgroup_path,
                socket_path: rec.socket_path,
                error,
            });
        }
        outcomes.sort_by_key(|o| o.job_id);
        outcomes
    }

    /// Read all currently persisted broker records under `state_dir`.
    pub fn list_persisted_records(&self) -> io::Result<Vec<PersistedGpuBrokerRecord>> {
        let entries = match fs::read_dir(&self.config.state_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut records = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("broker-") || !name_str.ends_with(".state") {
                continue;
            }
            let text = fs::read_to_string(entry.path())?;
            if let Some(rec) = parse_broker_record(&text) {
                records.push(rec);
            }
        }
        records.sort_by_key(|r| r.job_id);
        Ok(records)
    }

    /// Load a single persisted broker record for `job_id`, if present.
    pub fn load_record(&self, job_id: JobId) -> io::Result<Option<PersistedGpuBrokerRecord>> {
        let path = self.record_path(job_id);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(parse_broker_record(&text)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn socket_path(&self, job_id: JobId) -> PathBuf {
        self.config
            .state_dir
            .join(format!("gpuio-{}-{}.sock", job_id.shard, job_id.sequence))
    }

    fn record_path(&self, job_id: JobId) -> PathBuf {
        self.config
            .state_dir
            .join(format!("broker-{}-{}.state", job_id.shard, job_id.sequence))
    }

    fn remove_record_file(&self, job_id: JobId) -> io::Result<()> {
        fs::remove_file(self.record_path(job_id))
    }

    fn persist_record(&self, record: &PersistedGpuBrokerRecord) -> io::Result<()> {
        fs::create_dir_all(&self.config.state_dir)?;
        let cgroup_str = record.cgroup_path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cgroup_path is not valid UTF-8",
            )
        })?;
        let socket_str = record.socket_path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket_path is not valid UTF-8",
            )
        })?;
        if cgroup_str.contains('\n') || socket_str.contains('\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "persisted broker path must not contain newlines",
            ));
        }

        let payload = format!(
            "{BROKER_RECORD_HEADER}\njob_id={}:{}\npid={}\ncgroup_path={cgroup_str}\nsocket_path={socket_str}\n",
            record.job_id.shard, record.job_id.sequence, record.pid
        );

        let final_path = self.record_path(record.job_id);
        let seq = TMP_RECORD_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.config.state_dir.join(format!(
            ".broker-{}-{}.state.tmp.{}.{}",
            record.job_id.shard,
            record.job_id.sequence,
            std::process::id(),
            seq
        ));

        let mut file = File::create(&tmp_path)?;
        if let Err(err) = file
            .write_all(payload.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        drop(file);
        if let Err(err) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

impl crate::hooks::GpuBrokerCleaner for GpuBrokerManager {
    fn cleanup_job_broker(&self, job_id: JobId) -> Result<bool, String> {
        self.cleanup_job(job_id).map_err(|e| e.to_string())
    }
}

fn cgroup_name_for_job(job_id: JobId) -> String {
    format!("gpuio-{}-{}", job_id.shard, job_id.sequence)
}

fn parse_broker_record(text: &str) -> Option<PersistedGpuBrokerRecord> {
    let mut lines = text.lines();
    if lines.next()?.trim() != BROKER_RECORD_HEADER {
        return None;
    }
    let job_raw = lines.next()?.strip_prefix("job_id=")?;
    let (shard_s, seq_s) = job_raw.split_once(':')?;
    let job_id = JobId::new(shard_s.parse().ok()?, seq_s.parse().ok()?);
    let pid = lines.next()?.strip_prefix("pid=")?.parse().ok()?;
    let cgroup_path = PathBuf::from(lines.next()?.strip_prefix("cgroup_path=")?);
    let socket_path = PathBuf::from(lines.next()?.strip_prefix("socket_path=")?);
    if lines.next().is_some() {
        return None;
    }
    Some(PersistedGpuBrokerRecord {
        job_id,
        cgroup_path,
        socket_path,
        pid,
    })
}

enum ReadyEvent {
    Ready,
    StdoutEof,
    StderrEof(String),
}

fn wait_for_broker_ready(child: &mut Child, timeout: Duration) -> Result<(), GpuBrokerError> {
    let (tx, rx) = mpsc::channel();

    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        let _ = thread::Builder::new()
            .name("gpuio-ready-stdout".into())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if line.trim_start().starts_with("READY") {
                        let _ = tx_out.send(ReadyEvent::Ready);
                        return;
                    }
                }
                let _ = tx_out.send(ReadyEvent::StdoutEof);
            });
    } else {
        let _ = tx.send(ReadyEvent::StdoutEof);
    }

    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx;
        let _ = thread::Builder::new()
            .name("gpuio-ready-stderr".into())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                let mut collected = String::new();
                for line in reader.lines().map_while(Result::ok) {
                    if line.trim_start().starts_with("READY") {
                        let _ = tx_err.send(ReadyEvent::Ready);
                        return;
                    }
                    if collected.len() < 4096 {
                        if !collected.is_empty() {
                            collected.push('\n');
                        }
                        collected.push_str(&line);
                    }
                }
                let _ = tx_err.send(ReadyEvent::StderrEof(collected));
            });
    } else {
        let _ = tx.send(ReadyEvent::StderrEof(String::new()));
    }

    let deadline = Instant::now() + timeout;
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut stderr_buf = String::new();

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(GpuBrokerError::BrokerReadyTimeout {
                timeout,
                stderr: stderr_buf,
            });
        }
        let remaining = deadline.saturating_duration_since(now);
        match rx.recv_timeout(remaining) {
            Ok(ReadyEvent::Ready) => return Ok(()),
            Ok(ReadyEvent::StdoutEof) => {
                stdout_eof = true;
                if stdout_eof && stderr_eof {
                    let status = child.try_wait().ok().flatten().and_then(|s| s.code());
                    return Err(GpuBrokerError::BrokerExitedBeforeReady {
                        status,
                        stderr: stderr_buf,
                    });
                }
            }
            Ok(ReadyEvent::StderrEof(s)) => {
                stderr_eof = true;
                stderr_buf = s;
                if stdout_eof && stderr_eof {
                    let status = child.try_wait().ok().flatten().and_then(|s| s.code());
                    return Err(GpuBrokerError::BrokerExitedBeforeReady {
                        status,
                        stderr: stderr_buf,
                    });
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(GpuBrokerError::BrokerReadyTimeout {
                    timeout,
                    stderr: stderr_buf,
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.try_wait().ok().flatten().and_then(|s| s.code());
                return Err(GpuBrokerError::BrokerExitedBeforeReady {
                    status,
                    stderr: stderr_buf,
                });
            }
        }
    }
}
