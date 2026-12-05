//! Active-CUDA context inspection and in-place rollback teardown for [`NvidiaProxy`].

use std::fmt;
use std::sync::atomic::Ordering;

use crate::passthrough::{BrokerRole, BrokerTransport, PassthroughError, VirtualDeviceKind};

use super::NvidiaProxy;
use super::gate::GateState;
use super::os_desc::OsDescriptors;

/// Structured summary of live CUDA / NVIDIA driver state currently held by a sandbox.
///
/// Used to fail closed (`409 Conflict`) when a non-GPU snapshot (`gpu=False`) is
/// requested while any CUDA context, RM object, UVM descriptor/mapping, pinned
/// DMA extent, or GPU device mmap is active.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ActiveCudaContextSummary {
    /// Live NVIDIA RM root clients (`RootClient`).
    pub rm_clients: usize,
    /// Live RM compute/graphics/video contexts.
    pub rm_contexts: usize,
    /// Live non-root RM objects (devices, subdevices, contexts, memory, channels, etc.).
    pub rm_objects: usize,
    /// Tracked device VRAM + UVM bytes in the RM object tree.
    pub tracked_gpu_bytes: u64,
    /// Open `/dev/nvidia-uvm` descriptors in the passthrough FD table.
    pub open_uvm_fds: usize,
    /// Live tracked UVM range mappings.
    pub uvm_mappings: usize,
    /// Live driver-pinned host guest extents.
    pub pinned_extents: usize,
    /// Live OS-descriptor transient broker mappings.
    pub os_descriptor_mappings: usize,
    /// Live GPU BAR / memory mmap contexts.
    pub mmap_contexts: usize,
}

impl ActiveCudaContextSummary {
    /// Returns `true` if any active CUDA / NVIDIA driver state is present.
    #[must_use]
    pub const fn has_active_context(&self) -> bool {
        self.rm_clients > 0
            || self.rm_contexts > 0
            || self.rm_objects > 0
            || self.tracked_gpu_bytes > 0
            || self.open_uvm_fds > 0
            || self.uvm_mappings > 0
            || self.pinned_extents > 0
            || self.os_descriptor_mappings > 0
            || self.mmap_contexts > 0
    }
}

impl fmt::Display for ActiveCudaContextSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "rm_clients={}, rm_contexts={}, rm_objects={}, tracked_gpu_bytes={}, open_uvm_fds={}, uvm_mappings={}, pinned_extents={}, os_descriptor_mappings={}, mmap_contexts={}",
            self.rm_clients,
            self.rm_contexts,
            self.rm_objects,
            self.tracked_gpu_bytes,
            self.open_uvm_fds,
            self.uvm_mappings,
            self.pinned_extents,
            self.os_descriptor_mappings,
            self.mmap_contexts,
        )
    }
}

/// Summary of proxy and broker state torn down by [`NvidiaProxy::reset_for_in_place_rollback`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RollbackResetReport {
    /// Number of open guest GPU descriptors closed on the broker.
    pub closed_fds: usize,
    /// Number of live RM objects cleared from the proxy object tree.
    pub cleared_rm_objects: usize,
    /// Number of OS-descriptor transient broker mappings unmapped.
    pub released_os_desc_mappings: usize,
    /// Number of driver-pinned guest extents released.
    pub released_pinned_extents: usize,
    /// Number of tracked UVM range mappings cleared.
    pub cleared_uvm_mappings: usize,
    /// Number of tracked GPU mmap contexts cleared.
    pub cleared_mmap_contexts: usize,
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    /// Inspect live CUDA / NVIDIA driver state held by this proxy.
    #[must_use]
    pub fn active_cuda_context_summary(&self) -> ActiveCudaContextSummary {
        // Lock ordering follows `upgrade.rs`:
        // object_tree -> os_desc -> pinned -> mmap_contexts -> uvm_mappings.
        let (rm_clients, rm_contexts, rm_objects, tracked_gpu_bytes) = self.with_object_tree(|t| {
            let (clients, contexts, non_root) = t.active_rm_counts();
            (clients, contexts, non_root, t.total_tracked_gpu_bytes())
        });
        let open_uvm_fds = self
            .passthrough
            .open_fds()
            .into_iter()
            .filter(|fd| fd.device_kind == VirtualDeviceKind::NvidiaUvm)
            .count();
        let os_descriptor_mappings = self.os_descriptor_mappings();
        let pinned_extents = self.with_pinned_extents(|p| p.pin_count());
        let mmap_contexts = self
            .mmap_contexts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        let uvm_mappings = self
            .uvm_mappings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();

        ActiveCudaContextSummary {
            rm_clients,
            rm_contexts,
            rm_objects,
            tracked_gpu_bytes,
            open_uvm_fds,
            uvm_mappings,
            pinned_extents,
            os_descriptor_mappings,
            mmap_contexts,
        }
    }

    /// Returns `true` if the sandbox currently has an active CUDA context or live
    /// NVIDIA driver state (RM clients/contexts/allocations, open `/dev/nvidia-uvm`
    /// descriptor, UVM mappings, driver-pinned DMA extents, or GPU mmap contexts).
    ///
    /// Used by `rvisor-warden` to fail closed (`409 Conflict`) when a non-GPU
    /// snapshot (`gpu=False`) is requested while CUDA is active.
    #[must_use]
    pub fn has_active_cuda_context(&self) -> bool {
        self.active_cuda_context_summary().has_active_context()
    }

    /// Tear down all active guest GPU/CUDA state under the same warden and broker
    /// connection for an in-place rollback (`sb.rollback(snap)`).
    ///
    /// Closes every currently open guest GPU descriptor on the broker (causing the
    /// host NVIDIA driver to release all RM clients, contexts, VRAM allocations,
    /// and UVM state), unmaps all OS-descriptor transient broker mappings, clears
    /// driver-pinned extents, and resets all proxy tracking tables while preserving
    /// `assigned_gpus`, `capabilities`, `driver_abi`, and the live broker transport.
    ///
    /// Refuses if the proxy is attached in [`BrokerRole::Standby`] or has been
    /// fenced by a lease deadline / broker abandon.
    pub fn reset_for_in_place_rollback(&self) -> Result<RollbackResetReport, PassthroughError> {
        if self.passthrough.role() != BrokerRole::Active {
            return Err(PassthroughError::StandbyRoleViolation(
                "reset_for_in_place_rollback",
            ));
        }
        if self.passthrough.in_flight_tracker().is_fenced()
            || self.gate.state() == GateState::Fenced
        {
            return Err(PassthroughError::Fenced);
        }

        // 1. Close every open guest GPU descriptor on the broker FIRST so the host
        //    NVIDIA driver releases all RM clients, contexts, VRAM allocations, UVM
        //    state, and `os_lock_user_pages` DMA pins BEFORE any transient broker
        //    mapping or `GuestPin` is dropped (preventing any DMA use-after-free).
        let open_fds = self.passthrough.open_fds();
        let mut closed_fds = 0usize;
        let mut close_error: Option<PassthroughError> = None;
        for fd in open_fds {
            match self.passthrough.close_fd(fd.guest_fd) {
                Ok(_) => closed_fds += 1,
                Err(PassthroughError::UnknownGuestFd(_)) => {}
                Err(err) => {
                    if close_error.is_none() {
                        close_error = Some(err);
                    }
                }
            }
        }
        if let Some(err) = close_error {
            // Fail closed: if any broker FD failed to close, the host driver may still
            // hold live DMA (`os_lock_user_pages`) against OS-descriptor mirrors, so we
            // MUST NOT unmap transient broker mirrors or drop `GuestPin`s yet.
            return Err(err);
        }

        // 2. Now that all host driver FDs are closed and DMA has ceased, release any
        //    OS-descriptor transient broker mappings and `GuestPin`s.
        let taken_os_desc = {
            let mut guard = self.os_desc.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        let released_os_desc_mappings = taken_os_desc.pins.len();
        let mut released_os_desc_pins = 0usize;
        let mut unmap_error: Option<PassthroughError> = None;
        for (primary_pin, os_pin) in taken_os_desc.pins {
            self.with_pinned_extents_mut_inner(|t| {
                if t.unpin(primary_pin).is_ok() {
                    released_os_desc_pins += 1;
                }
                for extra in &os_pin.extra_pin_ids {
                    if t.unpin(*extra).is_ok() {
                        released_os_desc_pins += 1;
                    }
                }
            });
            if let Err(err) = self.passthrough.broker().unmap_transient(os_pin.mapping)
                && unmap_error.is_none()
            {
                unmap_error = Some(err);
            }
            drop(os_pin.pins);
        }

        // 3. Clear all remaining proxy tracking state cleanly (lock order preserved).
        let cleared_rm_objects = self.with_object_tree_mut(|t| t.clear());
        self.client_fds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self.os_desc.lock().unwrap_or_else(|e| e.into_inner()) = OsDescriptors::default();
        let remaining_pins = self.with_pinned_extents_mut_inner(|t| t.clear());
        let cleared_mmap_contexts = {
            let mut map = self.mmap_contexts.lock().unwrap_or_else(|e| e.into_inner());
            let count = map.len();
            map.clear();
            count
        };
        self.uvm_sharing_added
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.uvm_initialized_with_sharing
            .store(false, Ordering::Release);
        self.device_instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let cleared_uvm_mappings = {
            let mut map = self.uvm_mappings.lock().unwrap_or_else(|e| e.into_inner());
            let count = map.len();
            map.clear();
            count
        };

        if let Some(err) = unmap_error {
            return Err(err);
        }

        Ok(RollbackResetReport {
            closed_fds,
            cleared_rm_objects,
            released_os_desc_mappings,
            released_pinned_extents: released_os_desc_pins + remaining_pins,
            cleared_uvm_mappings,
            cleared_mmap_contexts,
        })
    }

    fn with_pinned_extents_mut_inner<R>(
        &self,
        f: impl FnOnce(&mut crate::pinned::PinnedExtentTracker) -> R,
    ) -> R {
        f(&mut self.pinned.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[cfg(test)]
#[path = "rollback_test.rs"]
mod tests;
