use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use rvisor_protocol::JobId;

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

/// Configuration for [`super::GpuBrokerManager`].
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

/// Errors returned by [`super::GpuBrokerManager`].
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
