//! In-place GPU rollback orchestration under the same warden process.
//!
//! Supports tearing down active CUDA checkpoint/driver/proxy state on an
//! existing [`NvidiaProxy`] + broker connection and either restoring a target
//! [`GpuSnapshotImage`] or resetting cleanly to a non-GPU / pre-CUDA baseline.

use crate::nvidia::{GateState, NvidiaProxy, RollbackResetReport};
use crate::object_tree::RmObjectTree;
use crate::passthrough::BrokerTransport;

use super::{
    CheckpointStorageMode, CudaCheckpointDriver, CustomStorageSink, DeviceRemapping,
    GpuSnapshotImage, GpuSnapshotOrchestrator, RestoreReport, SandboxProcessControl, SnapshotError,
    cleanup_restore_failure,
};

/// Target GPU state for [`GpuSnapshotOrchestrator::rollback_in_place`].
pub enum RollbackTarget<'a> {
    /// Tear down active GPU/CUDA state and restore a captured GPU snapshot image.
    GpuSnapshot(&'a GpuSnapshotImage),
    /// Tear down active GPU/CUDA state cleanly to a pre-CUDA / non-GPU baseline,
    /// preserving the broker connection and assigned GPUs so fresh CUDA contexts
    /// can be initialized afterwards.
    NonGpu,
}

/// Outcome summary returned by [`GpuSnapshotOrchestrator::rollback_in_place`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InPlaceRollbackReport {
    /// CUDA process TGIDs discovered and torn down from the pre-rollback state.
    pub torn_down_tgids: Vec<u32>,
    /// Proxy and broker teardown summary from the pre-rollback GPU state.
    pub reset: RollbackResetReport,
    /// Present when rolling back to [`RollbackTarget::GpuSnapshot`]; `None` for
    /// [`RollbackTarget::NonGpu`].
    pub restore: Option<RestoreReport>,
}

impl GpuSnapshotOrchestrator {
    /// Roll back a running GPU sandbox in place under the same warden process and
    /// broker connection to either a target [`GpuSnapshotImage`] or a clean non-GPU
    /// baseline.
    ///
    /// # Safety & Fail-Closed Guarantees
    ///
    /// 1. **Non-destructive pre-validation**: hardware/PCI/driver/slice-profile
    ///    compatibility, `CustomStorageSink` presence, and target `RmObjectTree`
    ///    decoding are validated BEFORE arming the gate or tearing down any live
    ///    GPU state. A rejected target leaves the live sandbox untouched.
    /// 2. **Clean teardown**: active CUDA processes are discovered across all
    ///    threads, the proxy gate is armed, in-flight mutators and ioctls drain,
    ///    tasks stop, active CUDA checkpoint state is torn down via
    ///    [`CudaCheckpointDriver::teardown_process`], and
    ///    [`NvidiaProxy::reset_for_in_place_rollback`] closes all guest GPU FDs
    ///    on the broker and releases OS-descriptor mappings and pinned extents
    ///    while preserving the broker connection and assigned GPUs.
    /// 3. **Target restore or clean non-GPU reset**:
    ///    - For [`RollbackTarget::GpuSnapshot`]: loads target `RmObjectTree`,
    ///      inherits headroom/spill/parked tasks, restores & unlocks target CUDA
    ///      processes with UUID remapping, drops headroom, unparks, resumes all,
    ///      and opens the gate.
    ///    - For [`RollbackTarget::NonGpu`]: verifies `!proxy.has_active_cuda_context()`,
    ///      clears spill window/headroom, resumes all tasks, and opens the gate.
    /// 4. **Fail-closed on post-teardown error**: if teardown, restore, unlock, or
    ///    resume fails after stopping the world, the world stays stopped and the
    ///    proxy gate stays armed (never silently reopened).
    pub fn rollback_in_place<'s, B: BrokerTransport>(
        &self,
        target: RollbackTarget<'_>,
        proxy: &NvidiaProxy<B>,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<InPlaceRollbackReport, SnapshotError> {
        // 1. Fail-closed non-destructive pre-checks BEFORE touching live state.
        if proxy.passthrough().in_flight_tracker().is_fenced()
            || proxy.gate().state() == GateState::Fenced
        {
            return Err(SnapshotError::Fenced);
        }

        let validated_target = match target {
            RollbackTarget::GpuSnapshot(image) => {
                if image.state.storage_mode == CheckpointStorageMode::CustomStorage
                    && custom_sink.is_none()
                {
                    return Err(SnapshotError::MissingCustomStorageSink);
                }
                let remapping = DeviceRemapping::compute(&image.hardware, proxy.assigned_gpus())?;
                let restored_tree = RmObjectTree::from_snapshot(&image.state.object_tree)
                    .map_err(|e| SnapshotError::CodecError(e.to_string()))?;
                Some((image, remapping, restored_tree))
            }
            RollbackTarget::NonGpu => None,
        };

        // 2. Arm gate, drain in-flight mutators & ioctls, then stop the world
        //    BEFORE discovering active CUDA processes so opens/exits cannot race.
        let was_gate_open = proxy.gate().state() == GateState::Open;
        if was_gate_open {
            proxy.arm_gate_after_locks(true)?;
        }

        let restore_gate_if_unmodified = |was_open: bool| {
            if was_open && proxy.gate().state() == GateState::Armed {
                proxy.open_gate();
            }
        };

        if let Err(err) = proxy
            .gate()
            .wait_active_mutators_drain(self.config.ioctl_drain_timeout)
        {
            restore_gate_if_unmodified(was_gate_open);
            return Err(err.into());
        }
        if let Err(err) = proxy
            .passthrough()
            .in_flight_tracker()
            .wait_quiesced_drain(self.config.ioctl_drain_timeout)
        {
            restore_gate_if_unmodified(was_gate_open);
            return Err(err.into());
        }
        if let Err(err) = process_ctrl.stop_the_world() {
            restore_gate_if_unmodified(was_gate_open);
            return Err(err);
        }

        // Point of no return: any failure from here onward leaves the world stopped
        // and the proxy gate armed (fail-closed).
        // 3. Discover live CUDA processes while stopped, tear down active checkpoint
        //    state, and reset proxy/broker FDs.
        let live_tgids: Vec<u32> = Self::discover_cuda_processes(proxy, process_ctrl)
            .into_iter()
            .collect();
        for &tgid in &live_tgids {
            driver.teardown_process(tgid)?;
        }
        process_ctrl.set_memory_headroom(0);
        let _ = process_ctrl.unpark_all_tasks();
        let _ = process_ctrl.drain_device_mapping_faults();

        let reset = proxy.reset_for_in_place_rollback()?;

        // 4. Restore target GPU snapshot OR finish clean non-GPU reset.
        match validated_target {
            None => {
                if proxy.has_active_cuda_context() {
                    let summary = proxy.active_cuda_context_summary();
                    return Err(SnapshotError::ProcessControl(format!(
                        "GPU state remained active after in-place non-GPU rollback reset ({summary})"
                    )));
                }
                process_ctrl.set_spill_window(None);
                if proxy.passthrough().in_flight_tracker().is_fenced() {
                    return Err(SnapshotError::Fenced);
                }
                process_ctrl.resume_all()?;
                proxy.open_gate();
                Ok(InPlaceRollbackReport {
                    torn_down_tgids: live_tgids,
                    reset,
                    restore: None,
                })
            }
            Some((image, remapping, restored_tree)) => {
                proxy.with_object_tree_mut(|t| *t = restored_tree);

                process_ctrl.set_spill_window(image.state.spill_window_bytes);
                process_ctrl.set_memory_headroom(image.state.headroom_bytes);
                if image.state.guest_ram_checkpoint_bytes > 0
                    && let Err(err) = process_ctrl
                        .allocate_guest_anonymous_ram(image.state.guest_ram_checkpoint_bytes)
                {
                    cleanup_restore_failure(process_ctrl, 0);
                    return Err(err);
                }
                for &tid in &image.state.parked_tasks {
                    process_ctrl.park_faulted_task(tid, 0);
                }

                let report = self.finish_restore(
                    image,
                    proxy,
                    process_ctrl,
                    driver,
                    custom_sink,
                    remapping,
                )?;
                Ok(InPlaceRollbackReport {
                    torn_down_tgids: live_tgids,
                    reset,
                    restore: Some(report),
                })
            }
        }
    }

    /// Convenience wrapper rolling back in place to a target [`GpuSnapshotImage`].
    pub fn rollback_in_place_to_gpu_snapshot<'s, B: BrokerTransport>(
        &self,
        image: &GpuSnapshotImage,
        proxy: &NvidiaProxy<B>,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
        custom_sink: Option<&(dyn CustomStorageSink + 's)>,
    ) -> Result<InPlaceRollbackReport, SnapshotError> {
        self.rollback_in_place(
            RollbackTarget::GpuSnapshot(image),
            proxy,
            process_ctrl,
            driver,
            custom_sink,
        )
    }

    /// Convenience wrapper rolling back in place to a clean non-GPU / pre-CUDA state.
    pub fn rollback_in_place_to_non_gpu<B: BrokerTransport>(
        &self,
        proxy: &NvidiaProxy<B>,
        process_ctrl: &mut dyn SandboxProcessControl,
        driver: &mut dyn CudaCheckpointDriver,
    ) -> Result<InPlaceRollbackReport, SnapshotError> {
        self.rollback_in_place(RollbackTarget::NonGpu, proxy, process_ctrl, driver, None)
    }
}
