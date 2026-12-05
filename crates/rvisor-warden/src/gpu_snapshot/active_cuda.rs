//! Opt-in GPU snapshotting (`gpu=False` default) and fail-closed active-CUDA
//! context detection (`#3163`, coordinated with `gpu` in `#3167`).

use std::fmt;

use rvisor_warden_control::error_codes;
use rvisor_warden_gpu::sandbox::InstalledSandboxGpus;

/// Host-side probe for whether a GPU-attached sandbox currently has an active
/// CUDA context (or live GPU RM/VRAM/device-FD state) that would be corrupted
/// by a CPU-only (`gpu=False`) snapshot.
///
/// Decoupled behind a trait so `InstalledSandboxGpus` can plug in a direct
/// `has_active_cuda_context(&self)` method from `rvisor-warden-gpu` (`#3167`)
/// while working immediately via existing public proxy state and remaining
/// unit-testable without physical GPUs.
pub trait GpuActiveContextProbe: Send + Sync {
    /// Returns `true` when the sandbox currently holds an open CUDA context or
    /// live GPU client/allocation/device-FD state.
    fn has_active_cuda_context(&self) -> bool;
}

impl GpuActiveContextProbe for InstalledSandboxGpus {
    #[cfg(target_os = "linux")]
    fn has_active_cuda_context(&self) -> bool {
        // Delegate directly to `rvisor-warden-gpu`'s authoritative Wave 4 probe (#3168).
        InstalledSandboxGpus::has_active_cuda_context(self)
    }

    #[cfg(not(target_os = "linux"))]
    fn has_active_cuda_context(&self) -> bool {
        false
    }
}

/// Structured refusal from control-socket snapshot request validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnapshotValidationError {
    /// `gpu=False` snapshot requested while a live CUDA context is open.
    /// Maps to [`error_codes::ACTIVE_CUDA_CONTEXT`] (`-18`, HTTP `409 Conflict`).
    ActiveCudaContext(String),
    /// Any other snapshot validation refusal.
    /// Maps to [`error_codes::SNAPSHOT_FAILED`] (`-16`).
    Rejected(String),
}

impl SnapshotValidationError {
    /// Wire error code for `RuntimeControlMessage::Error`.
    pub const fn error_code(&self) -> i32 {
        match self {
            Self::ActiveCudaContext(_) => error_codes::ACTIVE_CUDA_CONTEXT,
            Self::Rejected(_) => error_codes::SNAPSHOT_FAILED,
        }
    }

    /// Human-readable error message.
    pub fn message(&self) -> &str {
        match self {
            Self::ActiveCudaContext(msg) | Self::Rejected(msg) => msg,
        }
    }
}

impl fmt::Display for SnapshotValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for SnapshotValidationError {}

/// Validate a control-socket live snapshot request under Wave 4 opt-in GPU
/// snapshotting rules (`#3163`):
///
/// 1. Image-only exports (`SnapshotParts::FILESYSTEM` without `MEMORY`/`GPU`)
///    are always allowed on both GPU and non-GPU sandboxes.
/// 2. Non-GPU sandboxes refuse `SnapshotParts::GPU`.
/// 3. `SnapshotParts::GPU` requires both `SnapshotParts::MEMORY` and
///    `SnapshotParts::FILESYSTEM`.
/// 4. GPU sandboxes with `gpu=False` (`!parts.contains(GPU)` and `MEMORY` set):
///    - Fail closed if GPU state is torn down (`probe.is_none()`).
///    - Fail closed with [`SnapshotValidationError::ActiveCudaContext`]
///      (`error_codes::ACTIVE_CUDA_CONTEXT`, HTTP `409 Conflict`) if
///      `probe.has_active_cuda_context()` returns `true`.
///    - Succeed (CPU RAM + FS only, no GPU quiesce) when no CUDA context is open.
/// 5. GPU sandboxes with `gpu=True` (`parts.contains(GPU)`):
///    - Check pre-lock checkpointability (`is_checkpointable`) BEFORE any lock or
///      helper exec and refuse non-checkpointable state with `"NotCheckpointable: ..."`.
pub fn validate_control_snapshot_request_with_probe(
    has_gpus: bool,
    probe: Option<&dyn GpuActiveContextProbe>,
    is_checkpointable: Option<Result<(), String>>,
    parts: rvisor_protocol::SnapshotParts,
) -> Result<(), SnapshotValidationError> {
    if parts.is_image_only() {
        return Ok(());
    }
    let wants_gpu = parts.contains(rvisor_protocol::SnapshotParts::GPU);
    let wants_mem = parts.contains(rvisor_protocol::SnapshotParts::MEMORY);
    let wants_fs = parts.contains(rvisor_protocol::SnapshotParts::FILESYSTEM);
    if !has_gpus && wants_gpu {
        return Err(SnapshotValidationError::Rejected(
            "GPU snapshot requested on a sandbox without GPUs".into(),
        ));
    }
    if wants_gpu && !wants_mem {
        return Err(SnapshotValidationError::Rejected(
            "GPU snapshot requires SnapshotParts::MEMORY".into(),
        ));
    }
    if wants_gpu && !wants_fs {
        return Err(SnapshotValidationError::Rejected(
            "GPU snapshot requires SnapshotParts::FILESYSTEM".into(),
        ));
    }
    if has_gpus {
        if wants_gpu {
            match is_checkpointable {
                None => {
                    return Err(SnapshotValidationError::Rejected(
                        "GPU sandbox state is no longer live (torn down)".into(),
                    ));
                }
                Some(Err(reason)) => {
                    return Err(SnapshotValidationError::Rejected(format!(
                        "NotCheckpointable: {reason}"
                    )));
                }
                Some(Ok(())) => {}
            }
        } else {
            let Some(probe) = probe else {
                return Err(SnapshotValidationError::Rejected(
                    "GPU sandbox state is no longer live (torn down)".into(),
                ));
            };
            if probe.has_active_cuda_context() {
                return Err(SnapshotValidationError::ActiveCudaContext(
                    "active CUDA context open; pass gpu=True to capture GPU state or snapshot before initializing CUDA".into(),
                ));
            }
        }
    }
    Ok(())
}
