//! GPU lifecycle hook for in-place `sb.rollback(snap)` (`#3163`, `#3167`).

use rvisor_warden_gpu::sandbox::InstalledSandboxGpus;
use rvisor_warden_gpu::snapshot::DeviceRemapping;

use crate::error::WardenError;
use crate::exec::{ExecWatch, GuestExecutor};

use super::helper::run_gpu_checkpoint_resume_watched;

/// Pluggable GPU teardown and restore hook invoked during in-place sandbox rollback.
///
/// Decoupled behind a trait so `rvisor-warden-gpu` can plug in broker-level
/// client resets (`#3167`) while keeping the broker alive across in-place rollback
/// and enabling deterministic unit/integration testing without physical GPUs.
pub(crate) trait GpuRollbackHook: Send + Sync {
    /// Called immediately before pausing and tearing down the pre-rollback guest.
    ///
    /// Implementations must leave the GPU broker alive so the restored guest can
    /// re-attach to the same broker socket under the same `job_id`.
    fn before_rollback(
        &self,
        _installed: Option<&InstalledSandboxGpus>,
    ) -> Result<(), WardenError> {
        Ok(())
    }

    /// Called immediately after restoring a target snapshot manifest whose GPU
    /// state requires `rvisor-gpu-checkpoint resume`.
    fn after_rollback_restore(
        &self,
        executor: &GuestExecutor,
        remapping: &DeviceRemapping,
        watch: &ExecWatch<'_>,
        timeout_ms: u64,
    ) -> Result<(), String>;
}

/// Default production [`GpuRollbackHook`] wired to `rvisor-gpu-checkpoint resume`.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct DefaultGpuRollbackHook;

impl GpuRollbackHook for DefaultGpuRollbackHook {
    fn before_rollback(&self, installed: Option<&InstalledSandboxGpus>) -> Result<(), WardenError> {
        #[cfg(target_os = "linux")]
        if let Some(gpus) = installed {
            gpus.reset_for_in_place_rollback()
                .map_err(WardenError::Gpu)?;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = installed;
        Ok(())
    }

    fn after_rollback_restore(
        &self,
        executor: &GuestExecutor,
        remapping: &DeviceRemapping,
        watch: &ExecWatch<'_>,
        timeout_ms: u64,
    ) -> Result<(), String> {
        run_gpu_checkpoint_resume_watched(executor, remapping, watch, timeout_ms)
    }
}
