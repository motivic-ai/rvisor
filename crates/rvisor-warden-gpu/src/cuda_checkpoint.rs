//! Real Linux `cuda-checkpoint` drivers for [`crate::snapshot::GpuSnapshotOrchestrator`].
//!
//! Provides three [`CudaCheckpointDriver`] implementations:
//!
//! 1. `LibcudaCheckpointDriver` (`#[cfg(target_os = "linux")]`): calls
//!    `libcuda.so.1` `cuCheckpointProcess*` directly via `rvisor-warden-gpuio`
//!    with zero subprocess overhead.
//! 2. `RemoteCudaCheckpointDriver` (`#[cfg(target_os = "linux")]`): forwards
//!    checkpoint operations over an abstract byte channel (`RVGC` v1) to a
//!    callee running beside the target CUDA process (e.g., inside a sandbox or
//!    microVM).
//! 3. [`CudaCheckpointCliDriver`] (100% safe `std::process::Command`): invokes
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
//! The direct drivers invoke host CUDA APIs and therefore expect `tgid` to be the
//! **host Linux PID** of the stub process running `libcuda.so.1`, and return a
//! **host TID** from `get_restore_thread_id`. `RemoteCudaCheckpointDriver` passes
//! `tgid` in the **callee's** PID namespace.
//!
//! Note: `checkpoint_process` and `restore_process` in the direct drivers are
//! synchronous blocking calls without an independent driver timeout;
//! `checkpoint_process` returns `guest_ram_bytes: 0` because `libcuda`'s default
//! copy lands in the target process's own guest RAM, which the warden's memory
//! manager accounts for directly.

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

/// Returns `true` for CUDA driver `CUresult` codes that `cuCheckpointProcessGetState`
/// returns when a target PID has exited or never initialized a CUDA context (e.g. a
/// process that only opened `/dev/nvidiactl`).
#[cfg(target_os = "linux")]
const fn is_benign_no_cuda_context_cu_result(code: i32) -> bool {
    // 1 = CUDA_ERROR_INVALID_VALUE, 3 = CUDA_ERROR_NOT_INITIALIZED,
    // 304 = CUDA_ERROR_OPERATING_SYSTEM, 500 = CUDA_ERROR_NOT_FOUND,
    // 801 = CUDA_ERROR_NOT_SUPPORTED.
    matches!(code, 1 | 3 | 304 | 500 | 801)
}

fn is_benign_no_cuda_context_cli_detail(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("not found")
        || lower.contains("no such process")
        || lower.contains("not initialized")
        || lower.contains("not supported")
        || lower.contains("invalid value")
        || lower.contains("operating system")
        || lower.contains("no cuda")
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

    fn teardown_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
        let pid = tgid_to_pid(tgid)?;
        match self.inner.get_state(pid) {
            Ok(CuCheckpointState::Locked) => self.unlock_process(tgid),
            Ok(
                CuCheckpointState::Running
                | CuCheckpointState::Checkpointed
                | CuCheckpointState::Failed,
            ) => Ok(()),
            Err(CudaCheckpointError::NotSupported) => Ok(()),
            Err(CudaCheckpointError::DriverError { code, .. })
                if is_benign_no_cuda_context_cu_result(code) =>
            {
                Ok(())
            }
            Err(err) => Err(map_op_error(tgid, err, "running")),
        }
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

    fn teardown_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
        let _ = tgid_to_pid(tgid)?;
        let args = build_get_state_args(tgid);
        match self.run_cli(&args) {
            Ok(stdout) => {
                let state = parse_checkpoint_state(&stdout)
                    .map_err(|reason| CudaDriverError::OperationFailed { tgid, reason })?;
                match state {
                    CuCheckpointState::Locked => self.unlock_process(tgid),
                    CuCheckpointState::Running
                    | CuCheckpointState::Checkpointed
                    | CuCheckpointState::Failed => Ok(()),
                }
            }
            Err(CliFailure::NonZero { ref detail })
                if is_benign_no_cuda_context_cli_detail(detail) =>
            {
                Ok(())
            }
            Err(err) => Err(err.into_op_error(tgid, &self.binary_path, &args)),
        }
    }
}

// ---------------------------------------------------------------------------
// Remote Callee Driver over an Abstract Byte Channel (Linux)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod remote {
    use std::io::{self, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use rvisor_warden_gpuio::checkpoint_caller::{
        FRAME_HEADER_LEN, FrameHeader, MAX_FRAME_LEN, MessageKind, Request, RequestKind, Response,
        ResponseBody,
    };
    use rvisor_warden_gpuio::cuda_checkpoint::{
        CUDA_ERROR_ILLEGAL_STATE, CUDA_ERROR_NOT_READY, CUDA_ERROR_OUT_OF_MEMORY,
        CUDA_ERROR_TIMEOUT, CuCheckpointState,
    };

    use super::{
        duration_to_timeout_ms, is_benign_no_cuda_context_cu_result, remapping_to_uuid_pairs,
        tgid_to_pid,
    };
    use crate::snapshot::{
        CheckpointArtifact, CheckpointStorageMode, CudaCheckpointDriver, CudaDriverError,
        CustomStorageSink, DeviceRemapping, SandboxProcessControl,
    };

    /// Abstract byte channel between [`RemoteCudaCheckpointDriver`] and a remote callee.
    pub trait CheckpointChannel {
        /// Send one encoded `RVGC` request frame and return the response frame bytes
        /// before `deadline`, or an I/O error (including timeout).
        fn round_trip(&mut self, request: &[u8], deadline: Instant) -> io::Result<Vec<u8>>;
    }

    fn remaining_or_timeout(deadline: Instant) -> io::Result<Duration> {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "checkpoint channel deadline exceeded",
            ));
        }
        // Clamp to 1 us so SO_RCVTIMEO/SO_SNDTIMEO never rounds down to 0 (infinite).
        Ok(deadline.duration_since(now).max(Duration::from_micros(1)))
    }

    fn write_all_with_deadline(
        stream: &mut UnixStream,
        mut buf: &[u8],
        deadline: Instant,
    ) -> io::Result<()> {
        while !buf.is_empty() {
            let rem = remaining_or_timeout(deadline)?;
            stream.set_write_timeout(Some(rem))?;
            match stream.write(buf) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "checkpoint channel closed during write",
                    ));
                }
                Ok(n) => buf = &buf[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "checkpoint channel write timed out",
                    ));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_exact_with_deadline(
        stream: &mut UnixStream,
        buf: &mut [u8],
        deadline: Instant,
    ) -> io::Result<()> {
        let mut read = 0usize;
        while read < buf.len() {
            let rem = remaining_or_timeout(deadline)?;
            stream.set_read_timeout(Some(rem))?;
            match stream.read(&mut buf[read..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "checkpoint callee closed connection",
                    ));
                }
                Ok(n) => read += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "checkpoint channel read timed out",
                    ));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    impl CheckpointChannel for UnixStream {
        fn round_trip(&mut self, request: &[u8], deadline: Instant) -> io::Result<Vec<u8>> {
            self.set_nonblocking(false)?;
            write_all_with_deadline(self, request, deadline)?;

            let mut hdr_buf = [0u8; FRAME_HEADER_LEN];
            read_exact_with_deadline(self, &mut hdr_buf, deadline)?;
            let header = FrameHeader::decode(&hdr_buf).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid response frame header: {e}"),
                )
            })?;
            if header.msg_kind != MessageKind::Response {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected RVGC response frame",
                ));
            }

            let total_len = FRAME_HEADER_LEN + header.payload_len as usize;
            let mut frame = vec![0u8; total_len];
            frame[..FRAME_HEADER_LEN].copy_from_slice(&hdr_buf);
            if header.payload_len > 0 {
                read_exact_with_deadline(self, &mut frame[FRAME_HEADER_LEN..], deadline)?;
            }
            Ok(frame)
        }
    }

    /// Per-operation RPC deadline configuration for [`RemoteCudaCheckpointDriver`].
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub struct RemoteCheckpointTimeouts {
        /// Deadline for `get_state`.
        pub get_state: Duration,
        /// Deadline for `get_restore_thread_id`.
        pub get_restore_thread_id: Duration,
        /// Extra margin added to the caller's `lock_process` timeout.
        pub lock_margin: Duration,
        /// Deadline for `lock_process` when the caller supplies `Duration::ZERO`.
        pub lock_no_timeout: Duration,
        /// Deadline for `checkpoint_process`.
        pub checkpoint: Duration,
        /// Deadline for `restore_process`.
        pub restore: Duration,
        /// Deadline for `unlock_process`.
        pub unlock: Duration,
    }

    impl Default for RemoteCheckpointTimeouts {
        fn default() -> Self {
            Self {
                get_state: Duration::from_secs(5),
                get_restore_thread_id: Duration::from_secs(5),
                lock_margin: Duration::from_secs(5),
                lock_no_timeout: Duration::from_secs(30),
                checkpoint: Duration::from_secs(120),
                restore: Duration::from_secs(120),
                unlock: Duration::from_secs(10),
            }
        }
    }

    struct RemoteDriverState<C> {
        channel: C,
        next_seq: u64,
        poisoned: Option<String>,
    }

    /// [`CudaCheckpointDriver`] forwarding operations over an abstract byte channel
    /// (`RVGC` v1) to an untrusted remote callee running beside the CUDA process.
    ///
    /// Any I/O error, deadline expiration, or protocol violation poisons the driver so
    /// every subsequent call fails fast without touching the desynchronized channel.
    pub struct RemoteCudaCheckpointDriver<C> {
        state: Mutex<RemoteDriverState<C>>,
        timeouts: RemoteCheckpointTimeouts,
    }

    impl<C> std::fmt::Debug for RemoteCudaCheckpointDriver<C> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RemoteCudaCheckpointDriver")
                .field("timeouts", &self.timeouts)
                .field("poisoned", &self.is_poisoned())
                .finish_non_exhaustive()
        }
    }

    impl<C> RemoteCudaCheckpointDriver<C> {
        /// Wrap `channel` with [`RemoteCheckpointTimeouts::default`].
        pub fn new(channel: C) -> Self {
            Self::with_timeouts(channel, RemoteCheckpointTimeouts::default())
        }

        /// Wrap `channel` with explicit per-operation deadlines.
        pub fn with_timeouts(channel: C, timeouts: RemoteCheckpointTimeouts) -> Self {
            Self {
                state: Mutex::new(RemoteDriverState {
                    channel,
                    next_seq: 1,
                    poisoned: None,
                }),
                timeouts,
            }
        }

        /// Return the configured per-operation deadlines.
        pub const fn timeouts(&self) -> RemoteCheckpointTimeouts {
            self.timeouts
        }

        /// Returns `true` if a protocol violation, I/O error, or timeout poisoned this driver.
        pub fn is_poisoned(&self) -> bool {
            match self.state.lock() {
                Ok(guard) => guard.poisoned.is_some(),
                Err(_) => true,
            }
        }
    }

    fn make_error(tgid: u32, is_lock: bool, reason: String) -> CudaDriverError {
        if is_lock {
            CudaDriverError::LockFailed { tgid, reason }
        } else {
            CudaDriverError::OperationFailed { tgid, reason }
        }
    }

    fn format_detail(prefix: &str, detail: &str) -> String {
        if detail.is_empty() {
            prefix.into()
        } else {
            format!("{prefix}: {detail}")
        }
    }

    fn deadline_from(budget: Duration) -> Instant {
        let now = Instant::now();
        now.checked_add(budget)
            .unwrap_or_else(|| now + Duration::from_secs(3600))
    }

    impl<C: CheckpointChannel> RemoteCudaCheckpointDriver<C> {
        /// Query the current [`CuCheckpointState`] of CUDA process `tgid` on the callee.
        pub fn get_state(&self, tgid: u32) -> Result<CuCheckpointState, CudaDriverError> {
            match self.call(
                tgid,
                RequestKind::GetState,
                self.timeouts.get_state,
                "running",
                false,
            )? {
                ResponseBody::State(state) => Ok(state),
                _ => Err(make_error(tgid, false, "unexpected response body".into())),
            }
        }

        fn get_state_for_teardown(
            &self,
            tgid: u32,
        ) -> Result<Option<CuCheckpointState>, CudaDriverError> {
            match self.call_checked(tgid, RequestKind::GetState, self.timeouts.get_state, false)? {
                ResponseBody::State(state) => Ok(Some(state)),
                ResponseBody::NotSupported { .. } => Ok(None),
                ResponseBody::CudaError { code, .. }
                    if is_benign_no_cuda_context_cu_result(code) =>
                {
                    Ok(None)
                }
                other => {
                    self.map_response_body(tgid, other, "running", false)?;
                    Err(make_error(tgid, false, "unexpected response body".into()))
                }
            }
        }

        fn lock_live(
            &self,
            tgid: u32,
            is_lock: bool,
        ) -> Result<std::sync::MutexGuard<'_, RemoteDriverState<C>>, CudaDriverError> {
            let guard = self.state.lock().map_err(|_| {
                make_error(
                    tgid,
                    is_lock,
                    "remote checkpoint driver mutex poisoned".into(),
                )
            })?;
            if let Some(reason) = &guard.poisoned {
                return Err(make_error(
                    tgid,
                    is_lock,
                    format!("remote checkpoint channel poisoned: {reason}"),
                ));
            }
            Ok(guard)
        }

        fn call_ack(
            &self,
            tgid: u32,
            kind: RequestKind,
            budget: Duration,
            expected_state: &'static str,
            is_lock: bool,
        ) -> Result<(), CudaDriverError> {
            match self.call(tgid, kind, budget, expected_state, is_lock)? {
                ResponseBody::Ack => Ok(()),
                _ => Err(make_error(tgid, is_lock, "unexpected response body".into())),
            }
        }

        fn call_checked(
            &self,
            tgid: u32,
            kind: RequestKind,
            budget: Duration,
            is_lock: bool,
        ) -> Result<ResponseBody, CudaDriverError> {
            let mut guard = self.lock_live(tgid, is_lock)?;
            let poison = |state: &mut RemoteDriverState<C>, msg: String| {
                state.poisoned = Some(msg.clone());
                make_error(tgid, is_lock, msg)
            };

            let pid =
                tgid_to_pid(tgid).map_err(|err| make_error(tgid, is_lock, err.to_string()))?;
            let expected_op = kind.op();
            let seq = guard.next_seq;
            let req_bytes = Request { seq, pid, kind }
                .encode()
                .map_err(|err| make_error(tgid, is_lock, err.to_string()))?;
            guard.next_seq = seq.wrapping_add(1);

            let deadline = deadline_from(budget);
            let resp_bytes = guard
                .channel
                .round_trip(&req_bytes, deadline)
                .map_err(|err| {
                    poison(&mut guard, format!("checkpoint channel I/O error: {err}"))
                })?;

            if Instant::now() > deadline {
                return Err(poison(
                    &mut guard,
                    "checkpoint response arrived past deadline".into(),
                ));
            }
            if resp_bytes.len() > MAX_FRAME_LEN {
                return Err(poison(
                    &mut guard,
                    format!(
                        "checkpoint response length {} exceeds max {MAX_FRAME_LEN}",
                        resp_bytes.len()
                    ),
                ));
            }
            let resp = Response::decode(&resp_bytes).map_err(|err| {
                poison(&mut guard, format!("malformed checkpoint response: {err}"))
            })?;
            if resp.seq != seq {
                return Err(poison(
                    &mut guard,
                    format!(
                        "checkpoint response sequence mismatch: expected {seq}, got {}",
                        resp.seq
                    ),
                ));
            }
            if resp.op.is_some_and(|op| op != expected_op) {
                return Err(poison(
                    &mut guard,
                    format!(
                        "checkpoint response op mismatch: expected {expected_op:?}, got {:?}",
                        resp.op
                    ),
                ));
            }

            if let ResponseBody::MalformedRequest { detail } = &resp.body {
                return Err(poison(
                    &mut guard,
                    format_detail("remote malformed request", detail),
                ));
            }
            if let ResponseBody::UnsupportedVersion { detail } = &resp.body {
                return Err(poison(
                    &mut guard,
                    format_detail("remote unsupported version", detail),
                ));
            }
            Ok(resp.body)
        }

        fn map_response_body(
            &self,
            tgid: u32,
            body: ResponseBody,
            expected_state: &'static str,
            is_lock: bool,
        ) -> Result<ResponseBody, CudaDriverError> {
            match body {
                ResponseBody::UnsupportedOp { detail } => Err(make_error(
                    tgid,
                    is_lock,
                    format_detail("remote unsupported op", &detail),
                )),
                ResponseBody::MalformedRequest { detail } => Err(make_error(
                    tgid,
                    is_lock,
                    format_detail("remote malformed request", &detail),
                )),
                ResponseBody::UnsupportedVersion { detail } => Err(make_error(
                    tgid,
                    is_lock,
                    format_detail("remote unsupported version", &detail),
                )),
                ResponseBody::LockTimeout { .. } => Err(CudaDriverError::LockTimeout { tgid }),
                ResponseBody::NotSupported { detail } => Err(make_error(
                    tgid,
                    is_lock,
                    format_detail("remote CUDA checkpoint API not supported", &detail),
                )),
                ResponseBody::CudaError { code, .. }
                    if is_lock && (code == CUDA_ERROR_NOT_READY || code == CUDA_ERROR_TIMEOUT) =>
                {
                    Err(CudaDriverError::LockTimeout { tgid })
                }
                ResponseBody::CudaError {
                    code: CUDA_ERROR_ILLEGAL_STATE,
                    ..
                } => Err(CudaDriverError::InvalidState {
                    tgid,
                    expected: expected_state,
                }),
                ResponseBody::CudaError {
                    code: CUDA_ERROR_OUT_OF_MEMORY,
                    ..
                } => Err(make_error(
                    tgid,
                    is_lock,
                    "CUDA checkpoint out of memory (driver did not report byte counts)".into(),
                )),
                ResponseBody::CudaError { code, detail } => Err(make_error(
                    tgid,
                    is_lock,
                    format_detail(&format!("remote CUDA error {code}"), &detail),
                )),
                body @ (ResponseBody::Ack
                | ResponseBody::State(_)
                | ResponseBody::RestoreThreadId(_)) => Ok(body),
            }
        }

        fn call(
            &self,
            tgid: u32,
            kind: RequestKind,
            budget: Duration,
            expected_state: &'static str,
            is_lock: bool,
        ) -> Result<ResponseBody, CudaDriverError> {
            let body = self.call_checked(tgid, kind, budget, is_lock)?;
            self.map_response_body(tgid, body, expected_state, is_lock)
        }
    }

    impl<C: CheckpointChannel> CudaCheckpointDriver for RemoteCudaCheckpointDriver<C> {
        fn uses_job_file_ipc(&self) -> bool {
            false
        }

        fn lock_process(&mut self, tgid: u32, timeout: Duration) -> Result<(), CudaDriverError> {
            let timeout_ms = duration_to_timeout_ms(timeout);
            let budget = if timeout.is_zero() {
                self.timeouts.lock_no_timeout
            } else {
                Duration::from_millis(u64::from(timeout_ms))
                    .saturating_add(self.timeouts.lock_margin)
            };
            self.call_ack(
                tgid,
                RequestKind::Lock { timeout_ms },
                budget,
                "running",
                true,
            )
        }

        fn unlock_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
            self.call_ack(
                tgid,
                RequestKind::Unlock,
                self.timeouts.unlock,
                "locked",
                false,
            )
        }

        fn get_restore_thread_id(&self, tgid: u32) -> Result<Option<u32>, CudaDriverError> {
            match self.call(
                tgid,
                RequestKind::GetRestoreThreadId,
                self.timeouts.get_restore_thread_id,
                "running",
                false,
            )? {
                ResponseBody::RestoreThreadId(tid) => Ok(tid),
                _ => Err(make_error(tgid, false, "unexpected response body".into())),
            }
        }

        fn checkpoint_process<'s>(
            &mut self,
            tgid: u32,
            mode: CheckpointStorageMode,
            _process_ctrl: &mut dyn SandboxProcessControl,
            _custom_sink: Option<&mut (dyn CustomStorageSink + 's)>,
        ) -> Result<CheckpointArtifact, CudaDriverError> {
            drop(self.lock_live(tgid, false)?);
            if mode == CheckpointStorageMode::CustomStorage {
                return Err(CudaDriverError::StorageError(
                    "R615+ custom storage API not supported by RemoteCudaCheckpointDriver".into(),
                ));
            }
            self.call_ack(
                tgid,
                RequestKind::Checkpoint,
                self.timeouts.checkpoint,
                "locked",
                false,
            )?;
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
            drop(self.lock_live(tgid, false)?);
            if artifact.tgid != tgid {
                return Err(CudaDriverError::OperationFailed {
                    tgid,
                    reason: format!(
                        "checkpoint artifact tgid {} does not match restore target {tgid}",
                        artifact.tgid
                    ),
                });
            }
            let pairs = remapping_to_uuid_pairs(remapping);
            self.call_ack(
                tgid,
                RequestKind::Restore { uuid_pairs: pairs },
                self.timeouts.restore,
                "checkpointed",
                false,
            )
        }

        fn teardown_process(&mut self, tgid: u32) -> Result<(), CudaDriverError> {
            match self.get_state_for_teardown(tgid)? {
                Some(CuCheckpointState::Locked) => self.unlock_process(tgid),
                Some(
                    CuCheckpointState::Running
                    | CuCheckpointState::Checkpointed
                    | CuCheckpointState::Failed,
                )
                | None => Ok(()),
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use remote::{CheckpointChannel, RemoteCheckpointTimeouts, RemoteCudaCheckpointDriver};
