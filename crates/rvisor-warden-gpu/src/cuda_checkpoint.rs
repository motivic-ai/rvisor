//! Real Linux `cuda-checkpoint` drivers for [`crate::snapshot::GpuSnapshotOrchestrator`].
//!
//! Provides two [`CudaCheckpointDriver`] implementations:
//!
//! 1. `LibcudaCheckpointDriver` (`#[cfg(target_os = "linux")]`): calls
//!    `libcuda.so.1` `cuCheckpointProcess*` directly via `rvisor-warden-gpuio`
//!    with zero subprocess overhead.
//! 2. [`CudaCheckpointCliDriver`] (100% safe `std::process::Command`): invokes
//!    the `cuda-checkpoint` CLI binary (default `/usr/local/bin/cuda-checkpoint`)
//!    as a comparator and fallback.
//!
//! ## Process placement & PID/TID boundary
//!
//! `LibcudaCheckpointDriver` calls `cuInit(0)` in the process that opens it, which
//! opens `/dev/nvidiactl`. In production it is therefore intended to run inside the
//! worker or a privileged checkpoint helper process—**never** inside the confined
//! sandbox warden (preserving the broker split and device-cgroup isolation).
//!
//! Both drivers invoke host CUDA APIs and therefore expect `tgid` to be the **host
//! Linux PID** of the stub process running `libcuda.so.1`, and return a **host TID**
//! from `get_restore_thread_id`. The warden/worker integration layer translates
//! guest/host PIDs and TIDs at the sandbox boundary.
//!
//! Note: `checkpoint_process` and `restore_process` are synchronous blocking calls
//! without an independent driver timeout; `checkpoint_process` returns
//! `guest_ram_bytes: 0` because `libcuda`'s default copy lands in the target process's
//! own guest RAM, which the warden's memory manager accounts for directly.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(target_os = "linux")]
pub use rvisor_warden_gpuio::cuda_checkpoint::CuCheckpointState;

#[cfg(target_os = "linux")]
use rvisor_warden_gpuio::cuda_checkpoint::{CudaCheckpointError, LibcudaCheckpoint};

use crate::snapshot::{
    CheckpointArtifact, CheckpointStorageMode, CudaCheckpointDriver, CudaDriverError,
    CustomStorageSink, DeviceRemapping, SandboxProcessControl,
};

/// Default filesystem path to NVIDIA's `cuda-checkpoint` CLI utility.
pub const DEFAULT_CUDA_CHECKPOINT_BIN: &str = "/usr/local/bin/cuda-checkpoint";

/// Portable CUDA process checkpoint state for non-Linux targets (mirrors
/// `rvisor_warden_gpuio::cuda_checkpoint::CuCheckpointState`).
#[cfg(not(target_os = "linux"))]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum CuCheckpointState {
    Running = 0,
    Locked = 1,
    Checkpointed = 2,
    Failed = 3,
}

#[cfg(not(target_os = "linux"))]
impl CuCheckpointState {
    /// Convert a raw `CUprocessState` integer into [`CuCheckpointState`].
    pub const fn try_from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Running),
            1 => Some(Self::Locked),
            2 => Some(Self::Checkpointed),
            3 => Some(Self::Failed),
            _ => None,
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl std::fmt::Display for CuCheckpointState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => write!(f, "running"),
            Self::Locked => write!(f, "locked"),
            Self::Checkpointed => write!(f, "checkpointed"),
            Self::Failed => write!(f, "failed"),
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Helpers (portable, unit-tested without a GPU)
// ---------------------------------------------------------------------------

/// Convert a lock [`Duration`] into milliseconds for `CUcheckpointLockArgs` / `--timeout`.
///
/// - `Duration::ZERO` maps to `0` (meaning no timeout in the CUDA checkpoint API).
/// - Any non-zero duration rounds up to at least `1` ms and saturates at `u32::MAX`.
pub fn duration_to_timeout_ms(timeout: Duration) -> u32 {
    if timeout.is_zero() {
        return 0;
    }
    let millis = timeout.as_millis();
    if millis == 0 {
        1
    } else if millis > u128::from(u32::MAX) {
        u32::MAX
    } else {
        millis as u32
    }
}

/// Validate a guest/host `tgid` (`u32`) as a positive Linux `pid` (`i32`).
pub fn tgid_to_pid(tgid: u32) -> Result<i32, CudaDriverError> {
    if tgid == 0 {
        return Err(CudaDriverError::OperationFailed {
            tgid,
            reason: "invalid CUDA process tgid 0".into(),
        });
    }
    i32::try_from(tgid).map_err(|_| CudaDriverError::OperationFailed {
        tgid,
        reason: format!("CUDA process tgid {tgid} exceeds i32::MAX"),
    })
}

/// Convert [`DeviceRemapping`] into `CUcheckpointGpuPair` byte-array pairs.
///
/// Returns an empty `Vec` when `remapping` is empty or every entry is an
/// identity mapping (`old == new`), so single-GPU and in-place restores pass
/// `gpuPairs = NULL, gpuPairsCount = 0`. When any GPU UUID is remapped, returns
/// every `(old_uuid, new_uuid)` pair in deterministic order (as required by
/// `cuCheckpointProcessRestore`).
pub fn remapping_to_uuid_pairs(remapping: &DeviceRemapping) -> Vec<([u8; 16], [u8; 16])> {
    if remapping.uuid_map.is_empty() || remapping.uuid_map.iter().all(|(old, new)| old == new) {
        return Vec::new();
    }
    remapping
        .uuid_map
        .iter()
        .map(|(old, new)| (*old.as_bytes(), *new.as_bytes()))
        .collect()
}

/// Format [`DeviceRemapping`] for `cuda-checkpoint --device-map old=new,...`.
///
/// Returns `None` when `remapping` is empty or purely identity.
/// Formats whole-GPU `GPU-...` UUIDs via [`crate::nvidia::GpuUuid`]'s `Display`;
/// MIG `MIG-...` UUID remapping is not yet supported.
pub fn format_device_map(remapping: &DeviceRemapping) -> Option<String> {
    if remapping.uuid_map.is_empty() || remapping.uuid_map.iter().all(|(old, new)| old == new) {
        return None;
    }
    let entries: Vec<String> = remapping
        .uuid_map
        .iter()
        .map(|(old, new)| format!("{old}={new}"))
        .collect();
    Some(entries.join(","))
}

/// Build CLI arguments for `cuda-checkpoint --action lock`.
pub fn build_lock_args(tgid: u32, timeout: Duration) -> Vec<String> {
    vec![
        "--action".into(),
        "lock".into(),
        "--pid".into(),
        tgid.to_string(),
        "--timeout".into(),
        duration_to_timeout_ms(timeout).to_string(),
    ]
}

/// Build CLI arguments for `cuda-checkpoint --action checkpoint`.
pub fn build_checkpoint_args(tgid: u32) -> Vec<String> {
    vec![
        "--action".into(),
        "checkpoint".into(),
        "--pid".into(),
        tgid.to_string(),
    ]
}

/// Build CLI arguments for `cuda-checkpoint --action restore`.
pub fn build_restore_args(tgid: u32, remapping: &DeviceRemapping) -> Vec<String> {
    let mut args = vec![
        "--action".into(),
        "restore".into(),
        "--pid".into(),
        tgid.to_string(),
    ];
    if let Some(map) = format_device_map(remapping) {
        args.push("--device-map".into());
        args.push(map);
    }
    args
}

/// Build CLI arguments for `cuda-checkpoint --action unlock`.
pub fn build_unlock_args(tgid: u32) -> Vec<String> {
    vec![
        "--action".into(),
        "unlock".into(),
        "--pid".into(),
        tgid.to_string(),
    ]
}

/// Build CLI arguments for `cuda-checkpoint --get-restore-tid`.
pub fn build_get_restore_tid_args(tgid: u32) -> Vec<String> {
    vec!["--get-restore-tid".into(), "--pid".into(), tgid.to_string()]
}

/// Build CLI arguments for `cuda-checkpoint --get-state`.
pub fn build_get_state_args(tgid: u32) -> Vec<String> {
    vec!["--get-state".into(), "--pid".into(), tgid.to_string()]
}

/// Parse stdout of `cuda-checkpoint --get-state --pid <pid>`.
pub fn parse_checkpoint_state(output: &str) -> Result<CuCheckpointState, String> {
    let trimmed = output.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "running" => Ok(CuCheckpointState::Running),
        "locked" => Ok(CuCheckpointState::Locked),
        "checkpointed" => Ok(CuCheckpointState::Checkpointed),
        "failed" => Ok(CuCheckpointState::Failed),
        _ => Err(format!(
            "unrecognized cuda-checkpoint state output: `{trimmed}`"
        )),
    }
}

/// Parse stdout of `cuda-checkpoint --get-restore-tid --pid <pid>`.
pub fn parse_restore_tid(output: &str) -> Result<u32, String> {
    let trimmed = output.trim();
    let tid: u32 = trimmed
        .parse()
        .map_err(|e| format!("invalid restore tid `{trimmed}`: {e}"))?;
    if tid == 0 {
        return Err("restore tid must be > 0".into());
    }
    Ok(tid)
}

// ---------------------------------------------------------------------------
// Direct libcuda.so.1 Driver (Linux)
// ---------------------------------------------------------------------------

/// Direct `libcuda.so.1` [`CudaCheckpointDriver`] backed by `rvisor-warden-gpuio`.
///
/// Avoids per-phase subprocess spawning (~32 ms / ~12% faster per 64 MiB cycle
/// than `cuda-checkpoint` CLI on RTX 5090; see `BENCHMARKS.md`).
#[cfg(target_os = "linux")]
#[derive(Copy, Clone, Debug)]
pub struct LibcudaCheckpointDriver {
    inner: LibcudaCheckpoint,
}

#[cfg(target_os = "linux")]
impl LibcudaCheckpointDriver {
    /// Open `libcuda.so.1` (cached process-globally in `rvisor-warden-gpuio`).
    pub fn open() -> Result<Self, CudaCheckpointError> {
        Ok(Self {
            inner: LibcudaCheckpoint::open()?,
        })
    }

    /// Wrap an already-opened [`LibcudaCheckpoint`] handle.
    pub const fn from_lib(inner: LibcudaCheckpoint) -> Self {
        Self { inner }
    }

    /// Query the current [`CuCheckpointState`] of CUDA process `tgid`.
    pub fn get_state(&self, tgid: u32) -> Result<CuCheckpointState, CudaDriverError> {
        let pid = tgid_to_pid(tgid)?;
        self.inner
            .get_state(pid)
            .map_err(|err| map_op_error(tgid, err, "running"))
    }
}

#[cfg(target_os = "linux")]
fn map_op_error(
    tgid: u32,
    err: CudaCheckpointError,
    expected_state: &'static str,
) -> CudaDriverError {
    match err {
        CudaCheckpointError::OutOfMemory => CudaDriverError::OperationFailed {
            tgid,
            reason: "CUDA checkpoint out of memory (driver did not report byte counts)".into(),
        },
        CudaCheckpointError::InvalidState => CudaDriverError::InvalidState {
            tgid,
            expected: expected_state,
        },
        other => CudaDriverError::OperationFailed {
            tgid,
            reason: other.to_string(),
        },
    }
}

#[cfg(target_os = "linux")]
impl CudaCheckpointDriver for LibcudaCheckpointDriver {
    fn uses_job_file_ipc(&self) -> bool {
        false
    }

    fn lock_process(&mut self, tgid: u32, timeout: Duration) -> Result<(), CudaDriverError> {
        let pid = tgid_to_pid(tgid).map_err(|err| CudaDriverError::LockFailed {
            tgid,
            reason: err.to_string(),
        })?;
        let timeout_ms = duration_to_timeout_ms(timeout);
        self.inner.lock(pid, timeout_ms).map_err(|err| match err {
            CudaCheckpointError::Timeout => CudaDriverError::LockTimeout { tgid },
            CudaCheckpointError::InvalidState => CudaDriverError::InvalidState {
                tgid,
                expected: "running",
            },
            other => CudaDriverError::LockFailed {
                tgid,
                reason: other.to_string(),
            },
        })
    }

    fn unlock_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
        let pid = tgid_to_pid(tgid)?;
        self.inner
            .unlock(pid)
            .map_err(|err| map_op_error(tgid, err, "locked"))
    }

    fn get_restore_thread_id(&self, tgid: u32) -> Result<Option<u32>, CudaDriverError> {
        let pid = tgid_to_pid(tgid)?;
        self.inner
            .get_restore_tid(pid)
            .map(Some)
            .map_err(|err| map_op_error(tgid, err, "running"))
    }

    fn checkpoint_process<'s>(
        &mut self,
        tgid: u32,
        mode: CheckpointStorageMode,
        _process_ctrl: &mut dyn SandboxProcessControl,
        _custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<CheckpointArtifact, CudaDriverError> {
        if mode == CheckpointStorageMode::CustomStorage {
            return Err(CudaDriverError::StorageError(
                "R615+ custom storage API not yet bound in LibcudaCheckpointDriver".into(),
            ));
        }
        let pid = tgid_to_pid(tgid)?;
        self.inner
            .checkpoint(pid)
            .map_err(|err| map_op_error(tgid, err, "locked"))?;
        Ok(CheckpointArtifact {
            tgid,
            opaque_driver_bytes: Vec::new(),
            guest_ram_bytes: 0,
            custom_extents: Vec::new(),
        })
    }

    fn restore_process<'s>(
        &mut self,
        tgid: u32,
        artifact: &CheckpointArtifact,
        remapping: &DeviceRemapping,
        _process_ctrl: &mut dyn SandboxProcessControl,
        _custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<(), CudaDriverError> {
        if artifact.tgid != tgid {
            return Err(CudaDriverError::OperationFailed {
                tgid,
                reason: format!(
                    "checkpoint artifact tgid {} does not match restore target {tgid}",
                    artifact.tgid
                ),
            });
        }
        let pid = tgid_to_pid(tgid)?;
        let pairs = remapping_to_uuid_pairs(remapping);
        self.inner
            .restore(pid, &pairs)
            .map_err(|err| map_op_error(tgid, err, "checkpointed"))
    }
}

// ---------------------------------------------------------------------------
// Subprocess `cuda-checkpoint` CLI Driver (100% safe comparator)
// ---------------------------------------------------------------------------

/// Safe [`CudaCheckpointDriver`] invoking the `cuda-checkpoint` CLI binary via
/// [`std::process::Command`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CudaCheckpointCliDriver {
    binary_path: PathBuf,
}

impl Default for CudaCheckpointCliDriver {
    fn default() -> Self {
        Self::with_default_path()
    }
}

impl CudaCheckpointCliDriver {
    /// Construct a CLI driver targeting `binary_path`.
    pub fn new(binary_path: impl Into<PathBuf>) -> Self {
        Self {
            binary_path: binary_path.into(),
        }
    }

    /// Construct a CLI driver targeting [`DEFAULT_CUDA_CHECKPOINT_BIN`].
    pub fn with_default_path() -> Self {
        Self::new(DEFAULT_CUDA_CHECKPOINT_BIN)
    }

    /// Return the configured `cuda-checkpoint` binary path.
    pub fn binary_path(&self) -> &Path {
        &self.binary_path
    }

    /// Query the current [`CuCheckpointState`] of CUDA process `tgid` via `--get-state`.
    pub fn get_state(&self, tgid: u32) -> Result<CuCheckpointState, CudaDriverError> {
        let _ = tgid_to_pid(tgid)?;
        let args = build_get_state_args(tgid);
        let stdout = self
            .run_cli(&args)
            .map_err(|err| err.into_op_error(tgid, &self.binary_path, &args))?;
        parse_checkpoint_state(&stdout)
            .map_err(|reason| CudaDriverError::OperationFailed { tgid, reason })
    }

    fn run_cli(&self, args: &[String]) -> Result<String, CliFailure> {
        let output = Command::new(&self.binary_path)
            .args(args)
            .output()
            .map_err(|err| CliFailure::Spawn(err.to_string()))?;

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            return Ok(stdout);
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_owned()
        } else if !stdout.trim().is_empty() {
            stdout.trim().to_owned()
        } else {
            format!("exited with status {}", output.status)
        };
        Err(CliFailure::NonZero { detail })
    }
}

enum CliFailure {
    Spawn(String),
    NonZero { detail: String },
}

impl CliFailure {
    fn is_lock_timeout(&self) -> bool {
        match self {
            Self::Spawn(_) => false,
            Self::NonZero { detail } => {
                let lower = detail.to_ascii_lowercase();
                lower.contains("timeout")
                    || lower.contains("timed out")
                    || lower.contains("not ready")
            }
        }
    }

    fn format_reason(&self, binary_path: &Path, args: &[String]) -> String {
        match self {
            Self::Spawn(err) => format!("failed to spawn `{}`: {err}", binary_path.display()),
            Self::NonZero { detail } => format!(
                "`{}` ({}) failed: {detail}",
                binary_path.display(),
                args.join(" ")
            ),
        }
    }

    fn into_op_error(self, tgid: u32, binary_path: &Path, args: &[String]) -> CudaDriverError {
        CudaDriverError::OperationFailed {
            tgid,
            reason: self.format_reason(binary_path, args),
        }
    }
}

impl CudaCheckpointDriver for CudaCheckpointCliDriver {
    fn uses_job_file_ipc(&self) -> bool {
        false
    }

    fn lock_process(&mut self, tgid: u32, timeout: Duration) -> Result<(), CudaDriverError> {
        if let Err(err) = tgid_to_pid(tgid) {
            return Err(CudaDriverError::LockFailed {
                tgid,
                reason: err.to_string(),
            });
        }
        let args = build_lock_args(tgid, timeout);
        self.run_cli(&args).map(|_| ()).map_err(|err| {
            if err.is_lock_timeout() {
                CudaDriverError::LockTimeout { tgid }
            } else {
                CudaDriverError::LockFailed {
                    tgid,
                    reason: err.format_reason(&self.binary_path, &args),
                }
            }
        })
    }

    fn unlock_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
        let _ = tgid_to_pid(tgid)?;
        let args = build_unlock_args(tgid);
        self.run_cli(&args)
            .map(|_| ())
            .map_err(|err| err.into_op_error(tgid, &self.binary_path, &args))
    }

    fn get_restore_thread_id(&self, tgid: u32) -> Result<Option<u32>, CudaDriverError> {
        let _ = tgid_to_pid(tgid)?;
        let args = build_get_restore_tid_args(tgid);
        let stdout = self
            .run_cli(&args)
            .map_err(|err| err.into_op_error(tgid, &self.binary_path, &args))?;
        let tid = parse_restore_tid(&stdout)
            .map_err(|reason| CudaDriverError::OperationFailed { tgid, reason })?;
        Ok(Some(tid))
    }

    fn checkpoint_process<'s>(
        &mut self,
        tgid: u32,
        mode: CheckpointStorageMode,
        _process_ctrl: &mut dyn SandboxProcessControl,
        _custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
    ) -> Result<CheckpointArtifact, CudaDriverError> {
        if mode == CheckpointStorageMode::CustomStorage {
            return Err(CudaDriverError::StorageError(
                "R615+ custom storage API not supported by cuda-checkpoint CLI driver".into(),
            ));
        }
        let _ = tgid_to_pid(tgid)?;
        let args = build_checkpoint_args(tgid);
        self.run_cli(&args)
            .map_err(|err| err.into_op_error(tgid, &self.binary_path, &args))?;
        Ok(CheckpointArtifact {
            tgid,
            opaque_driver_bytes: Vec::new(),
            guest_ram_bytes: 0,
            custom_extents: Vec::new(),
        })
    }

    fn restore_process<'s>(
        &mut self,
        tgid: u32,
        artifact: &CheckpointArtifact,
        remapping: &DeviceRemapping,
        _process_ctrl: &mut dyn SandboxProcessControl,
        _custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<(), CudaDriverError> {
        if artifact.tgid != tgid {
            return Err(CudaDriverError::OperationFailed {
                tgid,
                reason: format!(
                    "checkpoint artifact tgid {} does not match restore target {tgid}",
                    artifact.tgid
                ),
            });
        }
        let _ = tgid_to_pid(tgid)?;
        let args = build_restore_args(tgid, remapping);
        self.run_cli(&args)
            .map(|_| ())
            .map_err(|err| err.into_op_error(tgid, &self.binary_path, &args))
    }
}
