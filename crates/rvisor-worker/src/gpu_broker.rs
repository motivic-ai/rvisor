#![forbid(unsafe_code)]

//! Confined, unprivileged `rvisor-warden-gpuio` broker lifecycle management (Issue `#331`).
//!
//! For each GPU-enabled sandbox:
//! 1. Reads host GPU inventory via [`rvisor_warden_gpu::inventory::host_gpu_inventory`].
//! 2. Refuses placement if `broker_uid == 0` (root can escape the device cgroup or detach the
//!    BPF program), if `slots` is empty, or if any requested GPU appears in `inventory.gpu_errors`.
//! 3. Computes the exact character device allowlist (`DeviceRule::char(major, minor,
//!    ACCESS_READ | ACCESS_WRITE)`) from `inventory.nvidia.broker_nodes(slots)`.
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
use rvisor_warden_gpu::nvidia::GpuUuid;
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
    /// Executable invoked with `--personality gpuio --socket <path> --job-id <job_id>`.
    pub broker_binary: PathBuf,
    /// Non-root UID the broker process runs as. UID `0` is strictly refused.
    pub broker_uid: u32,
    /// Non-root GID the broker process runs as.
    pub broker_gid: u32,
    /// Maximum time to wait for the broker's `READY` line after `spawn()`.
    pub ready_timeout: Duration,
    /// Optional absolute host directory containing host-matching NVIDIA userspace
    /// libraries and tools passed to `rvisor-warden --nvidia-driver-layer <dir>`.
    pub nvidia_driver_layer: Option<PathBuf>,
}

impl GpuBrokerConfig {
    /// Create a configuration with `sysfs_root = "/"`, [`DEFAULT_BROKER_READY_TIMEOUT`],
    /// and `nvidia_driver_layer = None`.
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
            nvidia_driver_layer: None,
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
    /// Repeatable `--nvidia-gpu minor=...,id=...,uuid=...,pci=...[,pci-id=...][,vram=...][,model=...][,guest-uuid=...][,guest-pci=...][,mig=...]`
    pub nvidia_gpus: Vec<String>,
    /// Optional `--nvidia-dev-dir <dir>` when non-default.
    pub nvidia_dev_dir: Option<PathBuf>,
    /// Optional `--nvidia-driver-layer <dir>` for staging host-matching NVIDIA userspace libraries.
    pub nvidia_driver_layer: Option<PathBuf>,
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
        if let Some(ref driver_layer) = self.nvidia_driver_layer {
            args.push("--nvidia-driver-layer".to_owned());
            args.push(driver_layer.to_string_lossy().into_owned());
        }
        for adapter in &self.dxg_adapters {
            args.push("--dxg-adapter".to_owned());
            args.push(adapter.clone());
        }
        args
    }
}

/// Durable on-disk record of a pending or live confined broker under `state_dir`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistedGpuBrokerRecord {
    pub job_id: JobId,
    pub cgroup_path: PathBuf,
    pub socket_path: PathBuf,
    /// Filled after READY. Teardown uses the cgroup in either case.
    pub pid: Option<u32>,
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
    /// Whether the assigned GPU configuration is eligible for GPU checkpointing
    /// (`false` if any assigned slot is a MIG slice or `/dev/dxg`, `true` for
    /// compute-only whole NVIDIA GPUs).
    pub is_checkpointable: bool,
    /// Initial live tracked VRAM exposure bytes at broker launch (`0` until live
    /// guest allocations are reported via `WorkerShared::update_job_gpu_bytes`).
    pub initial_gpu_bytes: u64,
    /// Total device memory (MiB) across assigned GPU slots when reported by host
    /// inventory (`0` if any assigned slot did not report VRAM, e.g. under a stub).
    pub total_gpu_vram_mib: u64,
}

/// Result of cleaning up one orphaned broker record during worker restart reconciliation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrphanCleanupOutcome {
    pub job_id: JobId,
    pub cgroup_path: PathBuf,
    pub socket_path: PathBuf,
    pub error: Option<String>,
}

/// One live `gpuio` broker adopted by the green (standby) worker during live upgrade.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdoptedGpuBroker {
    pub job_id: JobId,
    pub pid: u32,
    pub cgroup_path: PathBuf,
    pub socket_path: PathBuf,
}

/// Summary of GPU broker adoption and orphan cleanup performed by a standby
/// (green) worker during live self-upgrade handover.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BrokerAdoptionReport {
    /// Handed-over brokers verified alive and adopted with cgroup, socket, and
    /// persisted record left intact.
    pub adopted: Vec<AdoptedGpuBroker>,
    /// Handed-over brokers whose process had already exited before adoption;
    /// cleaned up (`adopt -> kill -> remove cgroup -> remove socket -> remove record`)
    /// so their GPU slot(s) can be marked `Dirty` and scrubbed.
    pub dead_cleaned: Vec<OrphanCleanupOutcome>,
    /// Persisted brokers NOT in `handed_over_jobs`; torn down as orphans.
    pub orphans_cleaned: Vec<OrphanCleanupOutcome>,
}

/// Verify whether the broker described by `rec` is currently alive and reachable.
///
/// Requires a recorded nonzero PID and `rec.socket_path.exists()`. On Linux, also reads
/// `/proc/<pid>/stat` and returns `false` if the process is gone or in zombie
/// (`Z`) / dead (`X`/`x`) state.
pub fn is_broker_alive(rec: &PersistedGpuBrokerRecord) -> bool {
    let Some(pid) = rec.pid else {
        return false;
    };
    if pid == 0 || !rec.socket_path.exists() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(stat) = fs::read_to_string(&stat_path) else {
            return false;
        };
        // In `/proc/<pid>/stat`, field 2 `(comm)` can contain spaces or `)`,
        // so locate the last `')'` and inspect the immediately following state char.
        let Some(rparen) = stat.rfind(')') else {
            return false;
        };
        let Some(state) = stat[rparen + 1..].trim_start().chars().next() else {
            return false;
        };
        !matches!(state, 'Z' | 'X' | 'x')
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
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
                write!(f, "requested GPU is not assignable: {detail}")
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
                write!(f, "gpuio broker cleanup failed for {job_id}: {detail}")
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

/// Format one `--nvidia-gpu` flag value matching `rvisor-warden` / `SandboxGpus` syntax:
/// `minor=<n>,id=<id>,uuid=GPU-<uuid>,pci=<dddd:bb:ss.f>[,pci-id=...][,vram=...][,model=...][,guest-uuid=GPU-<uuid>][,guest-pci=<dddd:bb:ss.f>][,mig=<gi>:<ci>]`.
pub fn format_nvidia_gpu_spec(
    gpu: &NvidiaGpu,
    slot: &GpuSlotKey,
    guest_uuid: Option<GpuUuid>,
    guest_pci: Option<&str>,
) -> Result<String, GpuBrokerError> {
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
    if let Some(gp) = guest_pci
        && (gp.is_empty() || !validate_pci_bus_location(gp))
    {
        return Err(GpuBrokerError::MissingGpuMetadata {
            minor: gpu.device.minor,
            field: "guest-pci",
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
    if let Some(gu) = guest_uuid {
        spec.push_str(&format!(",guest-uuid={gu}"));
    }
    if let Some(gp) = guest_pci {
        spec.push_str(&format!(",guest-pci={gp}"));
    }
    if let (Some(gi), Some(ci)) = (slot.mig_gi_id, slot.mig_ci_id) {
        spec.push_str(&format!(",mig={gi}:{ci}"));
    }
    Ok(spec)
}

fn format_nvidia_gpu_flag(gpu: &NvidiaGpu, slot: &GpuSlotKey) -> Result<String, GpuBrokerError> {
    format_nvidia_gpu_spec(gpu, slot, None, None)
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
                            "slot {slot:?} ({}) listed in gpu_errors: {}",
                            err_entry.bus_location, err_entry.error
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
                        "slot {slot:?} unavailable; host gpu_errors: {}",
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

    /// Alias for [`Self::prepare_and_spawn`] matching the supervisor lifecycle naming.
    pub fn spawn_for_job(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<GpuBrokerHandle, GpuBrokerError> {
        self.prepare_and_spawn(job_id, slots)
    }

    /// Cleanly stop/clean up any previous confined broker for `job_id` (waiting for
    /// child exit and cgroup teardown) and spawn a fresh confined broker for `slots`.
    ///
    /// Used when a warden launch fails before `Ready` so a retry always attaches to a
    /// freshly initialized broker.
    pub fn restart_for_job(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<GpuBrokerHandle, GpuBrokerError> {
        let _ = self.cleanup_job(job_id)?;
        self.prepare_and_spawn(job_id, slots)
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

        let mut inventory = host_gpu_inventory(&self.config.sysfs_root).map_err(|e| {
            GpuBrokerError::InventoryRead(io::Error::new(
                e.kind(),
                format!("leased slots {slots:?}: {e}"),
            ))
        })?;

        let socket_path = self.socket_path(job_id);
        let nv = inventory
            .nvidia
            .as_mut()
            .ok_or_else(|| GpuBrokerError::GpuInErrorState {
                detail: format!(
                    "leased NVIDIA slot {:?} missing: current backend is {}",
                    slots[0],
                    if inventory.dxg.is_some() {
                        "DXG"
                    } else {
                        "absent"
                    }
                ),
            })?;
        check_nvidia_gpu_errors(nv, slots)?;
        // Best-effort RM driver enrichment (silently returns Ok(0) when /dev/nvidiactl is absent).
        let _ = nv.populate_driver_details();
        let current = nv.assignable_slots();
        for slot in slots {
            if !current.contains(slot) {
                return Err(GpuBrokerError::GpuInErrorState {
                    detail: format!(
                        "leased NVIDIA slot {slot:?} missing from current slots {current:?}"
                    ),
                });
            }
        }

        let driver_profile = resolve_nvidia_driver_profile(&nv.driver_version)?;
        let nodes = nv
            .broker_nodes(slots)
            .map_err(GpuBrokerError::BrokerNodes)?;

        let mut seen_minors = HashSet::new();
        let mut nvidia_gpus = Vec::new();
        let mut total_gpu_vram_mib: u64 = 0;
        let mut all_vram_known = !slots.is_empty();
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
            match gpu.vram_bytes {
                Some(bytes) if bytes > 0 => {
                    total_gpu_vram_mib =
                        total_gpu_vram_mib.saturating_add(bytes.div_ceil(1024 * 1024));
                }
                _ => {
                    all_vram_known = false;
                }
            }
            nvidia_gpus.push(format_nvidia_gpu_flag(gpu, slot)?);
        }
        if !all_vram_known {
            total_gpu_vram_mib = 0;
        }

        let is_checkpointable = slots
            .iter()
            .all(|s| s.mig_gi_id.is_none() && s.mig_ci_id.is_none());

        let warden_flags = WardenGpuFlags {
            broker_socket: socket_path.clone(),
            nvidia_driver: Some(driver_profile),
            nvidia_gpus,
            nvidia_dev_dir: None,
            nvidia_driver_layer: self.config.nvidia_driver_layer.clone(),
            dxg_adapters: Vec::new(),
        };
        let rules = device_rules_for_nodes(&nodes);
        let cgroup_name = cgroup_name_for_job(job_id);
        let cg = self
            .cgroup_factory
            .create(&self.config.cgroup_parent, &cgroup_name, &rules)
            .map_err(|source| GpuBrokerError::DeviceCgroupCreate {
                cgroup_name: cgroup_name.clone(),
                source,
            })?;
        let cgroup_path = cg.path().to_path_buf();

        let mut record = PersistedGpuBrokerRecord {
            job_id,
            cgroup_path: cgroup_path.clone(),
            socket_path: socket_path.clone(),
            pid: None,
        };
        if let Err(err) = self.persist_record(&record) {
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
            .arg(job_id.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            cmd.uid(self.config.broker_uid);
            cmd.gid(self.config.broker_gid);
        }

        if let Err(source) = cg.confine(&mut cmd) {
            self.remove_record_file(job_id)
                .map_err(GpuBrokerError::StatePersistence)?;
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
                self.remove_record_file(job_id)
                    .map_err(GpuBrokerError::StatePersistence)?;
                return Err(GpuBrokerError::SpawnFailed(err));
            }
        };

        let persisted_cg_path = cg.into_path();
        let pid = child.id();
        let ready = wait_for_broker_ready(&mut child, self.config.ready_timeout).and_then(|()| {
            record.pid = Some(pid);
            self.persist_record(&record)
                .map_err(GpuBrokerError::StatePersistence)
        });
        if let Err(err) = ready {
            self.teardown(job_id, persisted_cg_path, socket_path, Some(child))?;
            return Err(err);
        }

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
            is_checkpointable,
            initial_gpu_bytes: 0,
            total_gpu_vram_mib,
        })
    }

    /// Tear down the broker and device cgroup for `job_id` (`adopt -> kill -> reap -> remove`)
    /// and remove its socket and persisted record.
    ///
    /// Returns `Ok(true)` if a broker record or active child existed and was cleaned up,
    /// `Ok(false)` if no broker was tracked for `job_id`.
    pub fn cleanup_job(&self, job_id: JobId) -> Result<bool, GpuBrokerError> {
        let path = self.config.cgroup_parent.join(cgroup_name_for_job(job_id));
        let child = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
        let record = match self.load_record(job_id) {
            Ok(rec) => rec,
            Err(err) => {
                // Corrupt broker record (#2480 item 6): still revoke what the canonical
                // `gpuio-<shard>-<sequence>` cgroup name identifies, while keeping the
                // corrupt record file, the error, and the slot hold intact.
                if child.is_some() || path.try_exists().unwrap_or(false) {
                    let _ = self.revoke_cgroup_and_child(&path, child);
                    let _ = ignore_missing(fs::remove_file(self.socket_path(job_id)));
                }
                return Err(GpuBrokerError::StatePersistence(err));
            }
        };
        let group_present = path
            .try_exists()
            .map_err(GpuBrokerError::StatePersistence)?;
        if child.is_none() && record.is_none() && !group_present {
            return Ok(false);
        }
        self.teardown(
            job_id,
            record.as_ref().map_or(path, |r| r.cgroup_path.clone()),
            record
                .as_ref()
                .map_or_else(|| self.socket_path(job_id), |r| r.socket_path.clone()),
            child,
        )
        .map(|()| true)
    }

    /// Detach tracked [`Child`] handles for `handed_over_jobs` without killing
    /// the broker processes, removing their device cgroups, removing their
    /// sockets, or deleting their persisted records.
    ///
    /// Called by the outgoing (blue) worker after live-upgrade handover commits
    /// (`HandedOff`) so the running `gpuio` brokers stay alive inside their
    /// device cgroups while ownership passes to the standby (green) worker.
    ///
    /// Returns the number of tracked active children detached.
    pub fn release_handover_ownership(&self, handed_over_jobs: &HashSet<JobId>) -> usize {
        let mut guard = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut detached = 0usize;
        for job_id in handed_over_jobs {
            if let Some(child) = guard.remove(job_id) {
                // Dropping `std::process::Child` in Rust detaches the handle without
                // signalling or terminating the running broker process.
                drop(child);
                detached += 1;
            }
        }
        detached
    }

    /// Adopt live handed-over GPU brokers on the standby (green) worker and
    /// clean up any dead handed-over brokers or unreferenced orphans.
    ///
    /// Uses [`is_broker_alive`] for liveness verification.
    pub fn adopt_handover_brokers(
        &self,
        handed_over_jobs: &HashSet<JobId>,
    ) -> BrokerAdoptionReport {
        self.adopt_handover_brokers_with_probe(handed_over_jobs, is_broker_alive)
    }

    /// Variant of [`Self::adopt_handover_brokers`] accepting a custom liveness probe.
    pub fn adopt_handover_brokers_with_probe<F>(
        &self,
        handed_over_jobs: &HashSet<JobId>,
        is_alive: F,
    ) -> BrokerAdoptionReport
    where
        F: Fn(&PersistedGpuBrokerRecord) -> bool,
    {
        let records = match self.list_persisted_records() {
            Ok(records) => records,
            Err(err) => {
                eprintln!(
                    "rvisor-worker: failed to scan persisted gpuio brokers in {} during handover adoption: {err}",
                    self.config.state_dir.display()
                );
                return BrokerAdoptionReport::default();
            }
        };

        let mut report = BrokerAdoptionReport::default();
        for rec in records {
            if handed_over_jobs.contains(&rec.job_id) {
                if let Some(pid) = rec.pid
                    && is_alive(&rec)
                {
                    report.adopted.push(AdoptedGpuBroker {
                        job_id: rec.job_id,
                        pid,
                        cgroup_path: rec.cgroup_path,
                        socket_path: rec.socket_path,
                    });
                } else {
                    report.dead_cleaned.push(self.cleanup_persisted_record(rec));
                }
            } else {
                report
                    .orphans_cleaned
                    .push(self.cleanup_persisted_record(rec));
            }
        }
        report.adopted.sort_by_key(|a| a.job_id);
        report.dead_cleaned.sort_by_key(|o| o.job_id);
        report.orphans_cleaned.sort_by_key(|o| o.job_id);
        report
    }

    /// Revoke orphan access and return the reattached jobs with broker evidence.
    pub fn reconcile_orphaned_brokers(
        &self,
        reattached_jobs: &HashSet<JobId>,
    ) -> io::Result<HashSet<JobId>> {
        let mut recovered = HashSet::new();
        self.reconcile_into(reattached_jobs, &mut recovered)?;
        Ok(recovered)
    }

    pub(crate) fn reconcile_into(
        &self,
        reattached_jobs: &HashSet<JobId>,
        recovered: &mut HashSet<JobId>,
    ) -> io::Result<()> {
        let mut errors = Vec::new();
        let mut jobs = HashSet::new();
        collect_scan_errors(self.record_paths(), &mut errors, |path| {
            let name = path.file_name().and_then(|n| n.to_str());
            let job = name
                .and_then(|n| job_for_name(n.strip_suffix(".state")?, "broker-"))
                .ok_or_else(|| {
                    io::Error::other(format!("invalid broker record {}", path.display()))
                })?;
            jobs.insert(job);
            // A canonical filename is still GPU evidence when its record cannot be read.
            if reattached_jobs.contains(&job) {
                self.load_record(job)?;
            }
            Ok(())
        });
        collect_scan_errors(
            fs::read_dir(&self.config.cgroup_parent),
            &mut errors,
            |entry| {
                let name = entry.file_name();
                if name.as_encoded_bytes().starts_with(b"gpuio-") && entry.file_type()?.is_dir() {
                    let job = name
                        .to_str()
                        .and_then(|n| job_for_name(n, "gpuio-"))
                        .ok_or_else(|| {
                            io::Error::other(format!("invalid broker cgroup {name:?}"))
                        })?;
                    jobs.insert(job);
                }
                Ok(())
            },
        );
        for job in jobs {
            if reattached_jobs.contains(&job) {
                recovered.insert(job);
            } else if let Err(err) = self.cleanup_job(job) {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }

    fn cleanup_persisted_record(&self, rec: PersistedGpuBrokerRecord) -> OrphanCleanupOutcome {
        let child = self
            .active_children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rec.job_id);
        let error = self
            .teardown(
                rec.job_id,
                rec.cgroup_path.clone(),
                rec.socket_path.clone(),
                child,
            )
            .err()
            .map(|e| e.to_string());
        OrphanCleanupOutcome {
            job_id: rec.job_id,
            cgroup_path: rec.cgroup_path,
            socket_path: rec.socket_path,
            error,
        }
    }

    fn revoke_cgroup_and_child(&self, path: &Path, child: Option<Child>) -> io::Result<()> {
        let cg = self.cgroup_factory.adopt(path.to_owned());
        let kill = cg.kill();
        if let Some(mut child) = child {
            let _ = child.kill();
            child.wait()?;
        }
        if let Err(err) = kill
            && (err.kind() != io::ErrorKind::NotFound || path.try_exists()?)
        {
            // Drop can remove the cgroup. Keep its name visible to recovery on failure.
            cg.into_path();
            return Err(io::Error::new(
                err.kind(),
                format!("cgroup.kill {}: {err}", path.display()),
            ));
        }
        ignore_missing(cg.remove())
            .map_err(|e| io::Error::new(e.kind(), format!("cgroup.remove {}: {e}", path.display())))
    }

    fn teardown(
        &self,
        job_id: JobId,
        path: PathBuf,
        socket: PathBuf,
        child: Option<Child>,
    ) -> Result<(), GpuBrokerError> {
        let cleanup = || -> io::Result<()> {
            self.revoke_cgroup_and_child(&path, child)?;
            let named = self.config.cgroup_parent.join(cgroup_name_for_job(job_id));
            if named != path && named.try_exists()? {
                self.revoke_cgroup_and_child(&named, None)?;
            }
            ignore_missing(fs::remove_file(socket))?;
            ignore_missing(self.remove_record_file(job_id))
        };
        cleanup().map_err(|e| GpuBrokerError::CleanupFailed {
            job_id,
            detail: e.to_string(),
        })
    }

    /// Read all currently persisted broker records under `state_dir`.
    pub fn list_persisted_records(&self) -> io::Result<Vec<PersistedGpuBrokerRecord>> {
        let mut records = Vec::new();
        for path in self.record_paths()? {
            let path = path?;
            let text = fs::read_to_string(&path).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("read broker record {}: {e}", path.display()),
                )
            })?;
            records.push(self.decode_record(&path, &text)?);
        }
        records.sort_by_key(|r| r.job_id);
        Ok(records)
    }

    fn record_paths(&self) -> io::Result<impl Iterator<Item = io::Result<PathBuf>>> {
        let entries = match fs::read_dir(&self.config.state_dir) {
            Ok(entries) => Some(entries),
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&self.config.state_dir)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(err) => return Err(err),
        };
        Ok(entries.into_iter().flatten().filter_map(|entry| {
            entry
                .map(|entry| {
                    let name = entry.file_name();
                    let name = name.as_encoded_bytes();
                    (name.starts_with(b"broker-") && name.ends_with(b".state"))
                        .then(|| entry.path())
                })
                .transpose()
        }))
    }

    /// Load a single persisted broker record for `job_id`, if present.
    pub fn load_record(&self, job_id: JobId) -> io::Result<Option<PersistedGpuBrokerRecord>> {
        let path = self.record_path(job_id);
        match fs::read_to_string(&path) {
            Ok(text) => self.decode_record(&path, &text).map(Some),
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn decode_record(&self, path: &Path, text: &str) -> io::Result<PersistedGpuBrokerRecord> {
        parse_broker_record(text)
            .filter(|r| {
                self.record_path(r.job_id) == path
                    && !r.cgroup_path.as_os_str().is_empty()
                    && !r.socket_path.as_os_str().is_empty()
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid broker record {}", path.display()),
                )
            })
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

        let pid = record
            .pid
            .map(|pid| format!("pid={pid}\n"))
            .unwrap_or_default();
        let payload = format!(
            "{BROKER_RECORD_HEADER}\njob_id={}\n{pid}cgroup_path={cgroup_str}\nsocket_path={socket_str}\n",
            record.job_id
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

fn collect_scan_errors<T>(
    entries: io::Result<impl Iterator<Item = io::Result<T>>>,
    errors: &mut Vec<String>,
    mut visit: impl FnMut(T) -> io::Result<()>,
) {
    match entries {
        Ok(entries) => {
            for entry in entries {
                if let Err(err) = entry.and_then(&mut visit) {
                    errors.push(err.to_string());
                }
            }
        }
        Err(err) => errors.push(err.to_string()),
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn cgroup_name_for_job(job_id: JobId) -> String {
    format!("gpuio-{}-{}", job_id.shard, job_id.sequence)
}

fn job_for_name(name: &str, prefix: &str) -> Option<JobId> {
    let (shard, sequence) = name.strip_prefix(prefix)?.split_once('-')?;
    let job = JobId::new(shard.parse().ok()?, sequence.parse().ok()?);
    (name == format!("{prefix}{}-{}", job.shard, job.sequence)).then_some(job)
}

fn parse_broker_record(text: &str) -> Option<PersistedGpuBrokerRecord> {
    let mut lines = text.lines();
    if lines.next()?.trim() != BROKER_RECORD_HEADER {
        return None;
    }
    let job_raw = lines.next()?.strip_prefix("job_id=")?;
    let job_id = job_raw.parse::<JobId>().ok()?;
    let mut line = lines.next()?;
    let pid = if let Some(raw) = line.strip_prefix("pid=") {
        line = lines.next()?;
        Some(raw.parse().ok()?)
    } else {
        None
    };
    let cgroup_path = PathBuf::from(line.strip_prefix("cgroup_path=")?);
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

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_warden_gpu::inventory::parse_gpu_uuid;
    use rvisor_warden_gpu::sandbox::{GpuFlags, SandboxDevices};

    fn sample_gpu(minor: u32, uuid: GpuUuid) -> NvidiaGpu {
        NvidiaGpu {
            bus_location: "0000:01:00.0".into(),
            model: "NVIDIA H100 80GB HBM3".into(),
            uuid: Some(uuid),
            pci_vendor_id: Some(0x10de),
            pci_device_id: Some(0x2330),
            pci_subsystem_vendor_id: None,
            pci_subsystem_device_id: None,
            vram_bytes: Some(80 * 1024 * 1024 * 1024),
            rm_gpu_id: Some(0x100),
            excluded: false,
            device: DeviceNode {
                path: PathBuf::from(format!("/dev/nvidia{minor}")),
                major: 195,
                minor,
                present: true,
            },
            caps: Vec::new(),
            mig_slots: Vec::new(),
        }
    }

    #[test]
    fn warden_gpu_flags_format_mig_guest_identity_and_driver_layer() {
        let host_uuid = parse_gpu_uuid("GPU-11111111-2222-3333-4444-555555555555").unwrap();
        let guest_uuid = parse_gpu_uuid("GPU-a1a2a3a4-a5a6-a7a8-a9aa-abacadaeafb0").unwrap();
        let gpu = sample_gpu(0, host_uuid);
        let mig_slot = GpuSlotKey::mig_slice(0, host_uuid, 2, 1);

        let spec = format_nvidia_gpu_spec(&gpu, &mig_slot, Some(guest_uuid), Some("0000:00:04.0"))
            .expect("format mig spec");
        assert!(spec.contains("pci=0000:01:00.0"), "{spec}");
        assert!(
            spec.contains("guest-uuid=GPU-a1a2a3a4-a5a6-a7a8-a9aa-abacadaeafb0"),
            "{spec}"
        );
        assert!(spec.contains("guest-pci=0000:00:04.0"), "{spec}");
        assert!(spec.contains("mig=2:1"), "{spec}");

        let warden_flags = WardenGpuFlags {
            broker_socket: PathBuf::from("/run/rvisor/gpuio.sock"),
            nvidia_driver: Some("580.196.11".into()),
            nvidia_gpus: vec![spec],
            nvidia_dev_dir: None,
            nvidia_driver_layer: Some(PathBuf::from("/var/lib/rvisor/nvidia-580")),
            dxg_adapters: Vec::new(),
        };
        let args = warden_flags.to_args();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--nvidia-driver-layer" && w[1] == "/var/lib/rvisor/nvidia-580"),
            "missing --nvidia-driver-layer in {args:?}"
        );

        let mut parsed = GpuFlags::default();
        for pair in args.as_chunks::<2>().0 {
            parsed.set(&pair[0], pair[1].clone()).unwrap();
        }
        let resolved = parsed.resolve().unwrap().unwrap();
        assert_eq!(
            resolved.driver_layer(),
            Some(Path::new("/var/lib/rvisor/nvidia-580"))
        );
        let SandboxDevices::Nvidia { gpus, .. } = resolved.devices else {
            panic!("expected NVIDIA devices");
        };
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].guest_uuid, Some(guest_uuid));
        let gp = gpus[0].guest_pci.expect("guest_pci");
        assert_eq!((gp.domain, gp.bus, gp.slot, gp.function), (0, 0, 4, 0));
        let mig = gpus[0].mig_slice.as_ref().expect("mig_slice");
        assert_eq!((mig.gi_id, mig.ci_id), (2, 1));
    }

    #[test]
    fn format_nvidia_gpu_spec_rejects_malformed_guest_pci() {
        let host_uuid = parse_gpu_uuid("GPU-11111111-2222-3333-4444-555555555555").unwrap();
        let gpu = sample_gpu(0, host_uuid);
        let slot = GpuSlotKey::whole_gpu(0, host_uuid);
        let err = format_nvidia_gpu_spec(&gpu, &slot, None, Some("not-a-pci")).unwrap_err();
        assert!(matches!(
            err,
            GpuBrokerError::MissingGpuMetadata {
                field: "guest-pci",
                ..
            }
        ));
    }

    #[test]
    fn cleanup_job_with_corrupt_record_revokes_canonical_cgroup_and_keeps_error_and_record() {
        use std::sync::Mutex as StdMutex;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "rvisor-2480-corrupt-rec-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cg_parent = root.join("cg");
        let state_dir = root.join("state");
        fs::create_dir_all(&cg_parent).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        let killed = Arc::new(StdMutex::new(Vec::<PathBuf>::new()));
        let removed = Arc::new(StdMutex::new(Vec::<PathBuf>::new()));

        #[derive(Debug)]
        struct RecordingCg {
            path: PathBuf,
            killed: Arc<StdMutex<Vec<PathBuf>>>,
            removed: Arc<StdMutex<Vec<PathBuf>>>,
        }
        impl DeviceCgroupHandle for RecordingCg {
            fn path(&self) -> &Path {
                &self.path
            }
            fn confine(&self, _: &mut Command) -> io::Result<()> {
                Ok(())
            }
            fn kill(&self) -> io::Result<()> {
                self.killed.lock().unwrap().push(self.path.clone());
                Ok(())
            }
            fn remove(self: Box<Self>) -> io::Result<()> {
                self.removed.lock().unwrap().push(self.path.clone());
                let _ = fs::remove_dir_all(&self.path);
                Ok(())
            }
            fn into_path(self: Box<Self>) -> PathBuf {
                self.path
            }
        }
        #[derive(Debug)]
        struct RecordingFactory {
            killed: Arc<StdMutex<Vec<PathBuf>>>,
            removed: Arc<StdMutex<Vec<PathBuf>>>,
        }
        impl DeviceCgroupFactory for RecordingFactory {
            fn create(
                &self,
                parent: &Path,
                name: &str,
                _: &[DeviceRule],
            ) -> io::Result<Box<dyn DeviceCgroupHandle>> {
                let p = parent.join(name);
                fs::create_dir_all(&p)?;
                Ok(Box::new(RecordingCg {
                    path: p,
                    killed: Arc::clone(&self.killed),
                    removed: Arc::clone(&self.removed),
                }))
            }
            fn adopt(&self, path: PathBuf) -> Box<dyn DeviceCgroupHandle> {
                Box::new(RecordingCg {
                    path,
                    killed: Arc::clone(&self.killed),
                    removed: Arc::clone(&self.removed),
                })
            }
        }

        let cfg = GpuBrokerConfig::new(
            &cg_parent,
            &state_dir,
            PathBuf::from("/nonexistent/broker"),
            1000,
            1000,
        );
        let mgr = GpuBrokerManager::with_cgroup_factory(
            cfg,
            Arc::new(RecordingFactory {
                killed: Arc::clone(&killed),
                removed: Arc::clone(&removed),
            }),
        );

        let job_id = JobId::new(2, 55);
        let canonical_cg = cg_parent.join(cgroup_name_for_job(job_id));
        fs::create_dir_all(&canonical_cg).unwrap();
        let corrupt_record = mgr.record_path(job_id);
        fs::write(&corrupt_record, b"NOT A VALID RECORD\n").unwrap();
        let sock = mgr.socket_path(job_id);
        fs::write(&sock, b"stale").unwrap();

        let err = mgr.cleanup_job(job_id).unwrap_err();
        assert!(
            matches!(err, GpuBrokerError::StatePersistence(_)),
            "expected StatePersistence error, got {err:?}"
        );
        assert_eq!(
            *killed.lock().unwrap(),
            vec![canonical_cg.clone()],
            "canonical cgroup must be killed even when broker record is corrupt"
        );
        assert_eq!(
            *removed.lock().unwrap(),
            vec![canonical_cg.clone()],
            "canonical cgroup must be removed even when broker record is corrupt"
        );
        assert!(
            !canonical_cg.exists(),
            "canonical cgroup dir should be gone"
        );
        assert!(!sock.exists(), "canonical socket should be removed");
        assert!(
            corrupt_record.exists(),
            "corrupt broker record must stay on disk so recovery keeps the hold"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
