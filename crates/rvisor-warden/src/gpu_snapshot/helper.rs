//! Control-socket GPU snapshot policy, guest checkpoint helper execution, and restore validation.

use rvisor_blob::BlobStore;
use rvisor_kernel_abi::errno::Errno;
use rvisor_protocol::{WardenExec, WardenExecResult};
use rvisor_warden_gpu::driver_layer::CHECKPOINT_HELPER_BIN;
use rvisor_warden_gpu::nvidia::AssignedGpu;
use rvisor_warden_gpu::object_tree::RmObjectTreeSnapshot;
use rvisor_warden_gpu::sandbox::{InstalledSandboxGpus, SandboxDevices, SandboxGpus};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, DeviceRemapping, GpuHardwareSpec, GpuSnapshotImage, GpuSnapshotState,
    SnapshotError as GpuSnapshotError,
};
use rvisor_warden_snapshot::{SnapshotManifest, SnapshotParts};

use crate::error::WardenError;
use crate::exec::{ECANCELED, ExecWatch, GuestExecutor};

use super::bridge::unpack_gpu_snapshot_meta;

/// Validate a control-socket live snapshot request against GPU attachment and
/// pre-lock checkpointability invariants.
///
/// Enforces:
/// 1. Non-GPU sandboxes refuse `SnapshotParts::GPU`.
/// 2. GPU sandboxes require `SnapshotParts::GPU`.
/// 3. `SnapshotParts::GPU` requires `SnapshotParts::MEMORY` and
///    `SnapshotParts::FILESYSTEM`.
/// 4. GPU sandboxes check `InstalledSandboxGpus::is_checkpointable()` BEFORE any
///    lock or thread spawn and refuse non-checkpointable state (MIG, UVM,
///    graphics/video, DXG, etc.) with `"NotCheckpointable: ..."`.
pub fn validate_control_snapshot_request(
    has_gpus: bool,
    installed_gpus: Option<&InstalledSandboxGpus>,
    parts: rvisor_protocol::SnapshotParts,
) -> Result<(), String> {
    if parts.is_image_only() {
        // Exporting a portable rootfs `RVIM` image never captures RAM or GPU state
        // and is valid on both GPU and non-GPU sandboxes.
        return Ok(());
    }
    let wants_gpu = parts.contains(rvisor_protocol::SnapshotParts::GPU);
    let wants_mem = parts.contains(rvisor_protocol::SnapshotParts::MEMORY);
    let wants_fs = parts.contains(rvisor_protocol::SnapshotParts::FILESYSTEM);
    if !has_gpus && wants_gpu {
        return Err("GPU snapshot requested on a sandbox without GPUs".into());
    }
    if has_gpus && !wants_gpu {
        return Err("snapshots of sandboxes with GPUs require SnapshotParts::GPU".into());
    }
    if wants_gpu && !wants_mem {
        return Err("GPU snapshot requires SnapshotParts::MEMORY".into());
    }
    if wants_gpu && !wants_fs {
        return Err("GPU snapshot requires SnapshotParts::FILESYSTEM".into());
    }
    if has_gpus {
        let Some(gpus) = installed_gpus else {
            return Err("GPU sandbox state is no longer live (torn down)".into());
        };
        if let Err(reason) = gpus.is_checkpointable() {
            return Err(format!("NotCheckpointable: {reason}"));
        }
    }
    Ok(())
}

/// Lock timeout passed to `rvisor-gpu-checkpoint quiesce --timeout-ms <N>`.
pub const GPU_CHECKPOINT_QUIESCE_TIMEOUT_MS: u64 = 15_000;

/// Fixed deadline for quiesce and for resume after capture, when memory is resident.
/// Allows the helper to unlock and exit after its shorter quiesce lock timeout.
pub const GPU_CHECKPOINT_EXEC_TIMEOUT_MS: u64 = 180_000;

/// Longest a manifest resume may go without bringing a page in from the snapshot.
pub const GPU_RESUME_STALL_TIMEOUT_MS: u64 = 180_000;

pub(super) const MAX_HELPER_STDOUT_BYTES: usize = 256;

const HELPER_EXIT_USAGE: i32 = 2;
const HELPER_EXIT_LOCK_TIMEOUT: i32 = 3;
const HELPER_EXIT_NOT_SUPPORTED: i32 = 4;

/// Classified error from `rvisor-gpu-checkpoint`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelperError {
    pub message: String,
    /// `false` only when the helper guarantees nothing was locked or
    /// checkpointed (`ENOENT` or exits 2, 3, 4).
    pub needs_rollback: bool,
}

fn assigned_gpus_from_sandbox_gpus(gpus: &SandboxGpus) -> Result<Vec<AssignedGpu>, WardenError> {
    match &gpus.devices {
        SandboxDevices::Nvidia {
            driver,
            gpus: configs,
            ..
        } => Ok(configs
            .iter()
            .enumerate()
            .map(|(idx, cfg)| AssignedGpu {
                virtual_index: idx as u32,
                virtual_gpu_id: 0x10000 + idx as u32,
                host_minor: cfg.host_minor,
                host_gpu_id: cfg.host_gpu_id,
                pci_domain: cfg.pci_domain,
                pci_bus: cfg.pci_bus,
                pci_slot: cfg.pci_slot,
                pci_function: cfg.pci_function,
                pci_vendor_id: cfg.pci_vendor_id,
                pci_device_id: cfg.pci_device_id,
                model_name: cfg.model_name.clone(),
                driver_version: if cfg.driver_version.is_empty() {
                    driver.clone()
                } else {
                    cfg.driver_version.clone()
                },
                host_uuid: cfg.uuid,
                total_vram_bytes: cfg.total_vram_bytes,
                mig_slice: cfg.mig_slice.clone(),
                guest_uuid: cfg.guest_uuid.unwrap_or(cfg.uuid),
                guest_pci: cfg.guest_pci,
            })
            .collect()),
        SandboxDevices::Dxg { .. } => Err(WardenError::Gpu(
            "WSL2 /dev/dxg sandboxes do not support GPU snapshot/restore".into(),
        )),
    }
}

/// Build the minimal [`GpuSnapshotImage`] recorded in a manifest for a
/// guest-helper-quiesced GPU snapshot (card identity and `GuestRam` storage).
pub fn build_helper_gpu_snapshot_image(
    gpus: &SandboxGpus,
) -> Result<GpuSnapshotImage, WardenError> {
    let assigned = assigned_gpus_from_sandbox_gpus(gpus)?;
    let hardware = GpuHardwareSpec::from_assigned(&assigned)
        .map_err(|err| WardenError::Gpu(err.to_string()))?;
    Ok(GpuSnapshotImage {
        hardware,
        state: GpuSnapshotState {
            headroom_bytes: 0,
            tracked_vram_bytes: 0,
            guest_ram_checkpoint_bytes: 0,
            spilled_bytes: 0,
            spill_window_bytes: None,
            storage_mode: CheckpointStorageMode::GuestRam,
            gate_armed: false,
            parked_tasks: Vec::new(),
            object_tree: RmObjectTreeSnapshot::default(),
        },
        cuda_processes: Vec::new(),
        pinned_extents: Vec::new(),
        custom_storage_extents: Vec::new(),
    })
}

/// Compute the UUID remapping from a validated GPU manifest image onto `target_gpus`.
pub fn compute_gpu_restore_remapping(
    image: &GpuSnapshotImage,
    target_gpus: &SandboxGpus,
) -> Result<DeviceRemapping, WardenError> {
    let target_assigned = assigned_gpus_from_sandbox_gpus(target_gpus)?;
    DeviceRemapping::compute(&image.hardware, &target_assigned).map_err(|err| match err {
        GpuSnapshotError::HardwareMismatch { reason } => WardenError::GpuHardwareMismatch(reason),
        err => WardenError::Gpu(err.to_string()),
    })
}

/// Sanitise the guest-controlled stdout of `rvisor-gpu-checkpoint` to the
/// first non-empty bounded, control-character-free line.
pub fn sanitize_helper_stdout(raw: &[u8]) -> String {
    let mut trimmed = String::new();
    for line in raw.split(|&b| b == b'\n' || b == b'\r') {
        let decoded = String::from_utf8_lossy(line);
        let mut clean = String::with_capacity(decoded.len().min(MAX_HELPER_STDOUT_BYTES));
        for ch in decoded.chars() {
            if ch == '\t' {
                clean.push(' ');
            } else if !ch.is_control() {
                clean.push(ch);
            }
        }
        let t = clean.trim();
        if !t.is_empty() {
            trimmed = t.to_owned();
            break;
        }
    }
    if trimmed.len() <= MAX_HELPER_STDOUT_BYTES {
        return trimmed;
    }
    let suffix = "...";
    let mut end = MAX_HELPER_STDOUT_BYTES.saturating_sub(suffix.len());
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &trimmed[..end])
}

/// Build the argv for `rvisor-gpu-checkpoint resume`, adding `--map old=new`
/// for each GPU whose UUID differs between manifest and target.
pub fn build_resume_argv(remapping: Option<&DeviceRemapping>) -> Vec<String> {
    let mut argv = vec![CHECKPOINT_HELPER_BIN.to_owned(), "resume".to_owned()];
    if let Some(remap) = remapping {
        for (&old_uuid, &new_uuid) in &remap.uuid_map {
            if old_uuid != new_uuid {
                argv.push("--map".to_owned());
                argv.push(format!("{old_uuid}={new_uuid}"));
            }
        }
    }
    argv
}

/// Translate the result of a `rvisor-gpu-checkpoint <step>` exec into a
/// fail-closed error carrying the step name, exit code, sanitised stdout line,
/// and whether a rollback `resume` is required.
pub fn classify_helper_result(step: &str, result: &WardenExecResult) -> Result<(), HelperError> {
    match result {
        WardenExecResult::Exited { exit_code: 0, .. } => Ok(()),
        WardenExecResult::Exited {
            exit_code, stdout, ..
        } => {
            let line = sanitize_helper_stdout(stdout);
            let (reason, needs_rollback) = match *exit_code {
                HELPER_EXIT_USAGE => ("refused: usage error", false),
                HELPER_EXIT_LOCK_TIMEOUT => ("refused: lock timeout", false),
                HELPER_EXIT_NOT_SUPPORTED => ("refused: not checkpointable", false),
                _ => ("failed", true),
            };
            let message = if line.is_empty() {
                format!("GPU {step} {reason} (exit {exit_code})")
            } else {
                format!("GPU {step} {reason} (exit {exit_code}): {line}")
            };
            Err(HelperError {
                message,
                needs_rollback,
            })
        }
        WardenExecResult::Failed { code, message } => {
            if *code == -Errno::ENOENT.raw() {
                Err(HelperError {
                    message: format!(
                        "GPU {step} refused: checkpoint helper `{CHECKPOINT_HELPER_BIN}` missing ({message})"
                    ),
                    needs_rollback: false,
                })
            } else if *code == -ECANCELED.raw() {
                Err(HelperError {
                    message: format!("GPU {step} cancelled ({message})"),
                    needs_rollback: true,
                })
            } else if *code == -Errno::ETIMEDOUT.raw() {
                Err(HelperError {
                    message: format!("GPU {step} failed: checkpoint helper timed out ({message})"),
                    needs_rollback: true,
                })
            } else {
                Err(HelperError {
                    message: format!(
                        "GPU {step} failed: could not execute checkpoint helper (code {code}: {message})"
                    ),
                    needs_rollback: true,
                })
            }
        }
    }
}

pub(crate) fn run_gpu_checkpoint_quiesce(executor: &GuestExecutor) -> Result<(), HelperError> {
    let result = executor.exec(WardenExec {
        argv: vec![
            CHECKPOINT_HELPER_BIN.to_owned(),
            "quiesce".to_owned(),
            "--timeout-ms".to_owned(),
            GPU_CHECKPOINT_QUIESCE_TIMEOUT_MS.to_string(),
        ],
        env: Vec::new(),
        workdir: None,
        timeout_ms: GPU_CHECKPOINT_EXEC_TIMEOUT_MS,
    });
    classify_helper_result("quiesce", &result)
}

pub(crate) fn run_gpu_checkpoint_resume(
    executor: &GuestExecutor,
    remapping: Option<&DeviceRemapping>,
) -> Result<(), String> {
    let result = executor.exec(WardenExec {
        argv: build_resume_argv(remapping),
        env: Vec::new(),
        workdir: None,
        timeout_ms: GPU_CHECKPOINT_EXEC_TIMEOUT_MS,
    });
    classify_helper_result("resume", &result).map_err(|err| err.message)
}

pub(crate) fn run_gpu_checkpoint_resume_watched(
    executor: &GuestExecutor,
    remapping: &DeviceRemapping,
    watch: &ExecWatch<'_>,
    timeout_ms: u64,
) -> Result<(), String> {
    let result = executor.exec_watched(
        WardenExec {
            argv: build_resume_argv(Some(remapping)),
            env: Vec::new(),
            workdir: None,
            timeout_ms,
        },
        watch,
    );
    classify_helper_result("resume", &result).map_err(|err| err.message)
}

/// Validate GPU manifest pairing, anti-tamper metadata/extent-tree integrity,
/// and target hardware/driver compatibility for `StartFromManifest`.
///
/// - Returns `Ok(None)` for a non-GPU sandbox restoring a non-GPU manifest.
/// - Fails closed with [`WardenError::Gpu`] on any GPU/non-GPU mismatch, missing
///   `SnapshotParts::MEMORY`/`GPU`, tampered `GpuSnapshotMeta` or `"RVGE"` extent
///   tree, or DXG target, and with [`WardenError::GpuHardwareMismatch`] when the
///   target's PCI id, driver version, slice profile or GPU count differs.
/// - Returns `Ok(Some((image, remapping)))` when a GPU manifest is valid and
///   compatible with `target_gpus`.
pub fn validate_gpu_manifest_for_restore(
    manifest: &SnapshotManifest,
    target_gpus: Option<&SandboxGpus>,
    store: &dyn BlobStore,
) -> Result<Option<(GpuSnapshotImage, DeviceRemapping)>, WardenError> {
    let manifest_has_gpu =
        manifest.gpu_meta.is_some() || manifest.parts.contains(SnapshotParts::GPU);
    match (target_gpus, manifest.gpu_meta.as_ref()) {
        (None, None) if !manifest_has_gpu => Ok(None),
        (None, _) => Err(WardenError::Gpu(
            "manifest contains GPU snapshot metadata but warden has no GPUs configured".into(),
        )),
        (Some(_), None) => Err(WardenError::Gpu(
            "manifest has no GPU snapshot metadata for a GPU sandbox".into(),
        )),
        (Some(gpus), Some(meta)) => {
            if !manifest.parts.contains(SnapshotParts::GPU) {
                return Err(WardenError::Gpu(
                    "GPU manifest sets gpu_meta without SnapshotParts::GPU".into(),
                ));
            }
            if !manifest.parts.contains(SnapshotParts::MEMORY) {
                return Err(WardenError::Gpu(
                    "GPU manifest sets SnapshotParts::GPU without SnapshotParts::MEMORY".into(),
                ));
            }
            let image = unpack_gpu_snapshot_meta(meta, store)
                .map_err(|err| WardenError::Gpu(err.to_string()))?;
            let remapping = compute_gpu_restore_remapping(&image, gpus)?;
            Ok(Some((image, remapping)))
        }
    }
}
