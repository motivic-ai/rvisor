use std::sync::atomic::{AtomicUsize, Ordering};

use rvisor_warden_gpu::sandbox::InstalledSandboxGpus;
use rvisor_warden_gpu::snapshot::DeviceRemapping;

use crate::error::WardenError;
use crate::exec::{ExecWatch, GuestExecutor};

use super::rollback::{DefaultGpuRollbackHook, GpuRollbackHook};

struct CountingRollbackHook {
    before_calls: AtomicUsize,
}

impl GpuRollbackHook for CountingRollbackHook {
    fn before_rollback(
        &self,
        _installed: Option<&InstalledSandboxGpus>,
    ) -> Result<(), WardenError> {
        self.before_calls.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn after_rollback_restore(
        &self,
        _executor: &GuestExecutor,
        _remapping: &DeviceRemapping,
        _watch: &ExecWatch<'_>,
        _timeout_ms: u64,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn default_gpu_rollback_hook_before_rollback_is_ok_without_installed_gpus() {
    let hook = DefaultGpuRollbackHook;
    assert!(hook.before_rollback(None).is_ok());
}

#[test]
fn custom_gpu_rollback_hook_tracks_before_rollback_invocation() {
    let hook = CountingRollbackHook {
        before_calls: AtomicUsize::new(0),
    };
    hook.before_rollback(None).unwrap();
    assert_eq!(hook.before_calls.load(Ordering::Acquire), 1);
}
