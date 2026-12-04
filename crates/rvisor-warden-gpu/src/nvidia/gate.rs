//! Pre-checkpoint snapshot gate synchronizing guest GPU operations and
//! checkpoint helper calls.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::passthrough::PassthroughError;

use super::types::{IoctlCaller, NvidiaError};

/// State of the proxy's pre-checkpoint ioctl gate.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GateState {
    /// Normal running state: allowed ioctls pass immediately.
    Open,
    /// Armed AFTER all CUDA process locks have succeeded: state-creating guest
    /// ioctls block until the gate opens while checkpoint helper ioctls pass through.
    Armed,
    /// Aborted by an urgent lease-deadline fence: held guest threads wake immediately.
    Fenced,
}

#[derive(Debug)]
struct GateInner {
    state: GateState,
    permanently_fenced: bool,
    held_waiters: usize,
    active_mutators: usize,
}

/// RAII guard tracking an in-flight state-mutating device open or ioctl so the
/// snapshot orchestrator can wait for all pre-arm mutators to finish before
/// auditing checkpointability or VRAM totals.
pub struct GateOperationGuard<'a> {
    gate: &'a SnapshotGate,
    tracked_mutator: bool,
}

impl Drop for GateOperationGuard<'_> {
    fn drop(&mut self) {
        if self.tracked_mutator {
            let mut inner = self.gate.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_mutators = inner.active_mutators.saturating_sub(1);
            if inner.active_mutators == 0 {
                self.gate.cv.notify_all();
            }
        }
    }
}

/// Synchronized snapshot gate preventing guest threads from opening new GPU
/// descriptors or creating new contexts, UVM allocations, or graphics/video
/// state between lock and unlock.
#[derive(Debug)]
pub struct SnapshotGate {
    inner: Mutex<GateInner>,
    cv: Condvar,
}

impl Default for SnapshotGate {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotGate {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(GateInner {
                state: GateState::Open,
                permanently_fenced: false,
                held_waiters: 0,
                active_mutators: 0,
            }),
            cv: Condvar::new(),
        }
    }

    /// Return current [`GateState`].
    pub fn state(&self) -> GateState {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).state
    }

    /// Number of guest threads currently blocked waiting on an armed gate.
    pub fn held_waiter_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_waiters
    }

    /// Number of state-mutating operations (device opens / allocations) currently in flight.
    pub fn active_mutator_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_mutators
    }

    /// Arm the gate ONLY once every CUDA process lock has returned.
    ///
    /// Passing `locks_acquired == false` returns [`NvidiaError::GateArmedBeforeLocks`].
    /// If the gate is already [`GateState::Fenced`], fencing is sticky and this
    /// returns `NvidiaError::Passthrough(PassthroughError::Fenced)`.
    pub fn arm_after_locks(&self, locks_acquired: bool) -> Result<(), NvidiaError> {
        if !locks_acquired {
            return Err(NvidiaError::GateArmedBeforeLocks);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced {
            return Err(NvidiaError::Passthrough(PassthroughError::Fenced));
        }
        inner.state = GateState::Armed;
        Ok(())
    }

    /// Wait until every in-flight state-mutating operation that entered before
    /// the gate was armed completes, aborting immediately if fenced.
    pub fn wait_active_mutators_drain(&self, timeout: Duration) -> Result<(), PassthroughError> {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.active_mutators > 0 {
            if inner.state == GateState::Fenced {
                return Err(PassthroughError::Fenced);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(PassthroughError::DrainTimedOut {
                    remaining: inner.active_mutators,
                });
            }
            let (new_inner, wait_res) = self
                .cv
                .wait_timeout(inner, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = new_inner;
            if inner.state == GateState::Fenced {
                return Err(PassthroughError::Fenced);
            }
            if wait_res.timed_out() && inner.active_mutators > 0 {
                return Err(PassthroughError::DrainTimedOut {
                    remaining: inner.active_mutators,
                });
            }
        }
        if inner.state == GateState::Fenced {
            return Err(PassthroughError::Fenced);
        }
        Ok(())
    }

    /// Open the gate and release every held guest thread.
    ///
    /// Does NOT overwrite [`GateState::Fenced`]; clearing a lease fence requires
    /// an explicit [`Self::clear_fence`] call after control-plane lease confirmation.
    pub fn open(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced {
            return;
        }
        inner.state = GateState::Open;
        self.cv.notify_all();
    }

    /// Fence the gate (e.g., on lease deadline), waking all held guest threads
    /// immediately with [`PassthroughError::Fenced`].
    pub fn fence(&self) {
        self.set_fence(false);
    }

    pub(super) fn set_fence(&self, permanent: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.permanently_fenced |= permanent;
        inner.state = GateState::Fenced;
        self.cv.notify_all();
    }

    /// Clear a lease fence after a fresh lease is granted, unless the proxy was abandoned.
    pub fn clear_fence(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced && !inner.permanently_fenced {
            inner.state = GateState::Open;
            self.cv.notify_all();
        }
    }

    /// Enter a gated operation, returning an RAII [`GateOperationGuard`] that
    /// tracks active mutators until the operation finishes.
    ///
    /// Only checkpoint-helper checkpoint-control calls (`helper_bypass == true`)
    /// pass through when [`GateState::Armed`]. State-creating guest operations
    /// block until the gate opens (or fail immediately if fenced).
    pub fn enter_operation(
        &self,
        helper_bypass: bool,
        creates_gpu_state: bool,
    ) -> Result<GateOperationGuard<'_>, PassthroughError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state == GateState::Fenced {
            return Err(PassthroughError::Fenced);
        }
        if helper_bypass || !creates_gpu_state {
            return Ok(GateOperationGuard {
                gate: self,
                tracked_mutator: false,
            });
        }

        if inner.state == GateState::Armed {
            inner.held_waiters += 1;
            while inner.state == GateState::Armed {
                inner = self.cv.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
            inner.held_waiters = inner.held_waiters.saturating_sub(1);
            if inner.state == GateState::Fenced {
                return Err(PassthroughError::Fenced);
            }
        }

        inner.active_mutators += 1;
        Ok(GateOperationGuard {
            gate: self,
            tracked_mutator: true,
        })
    }

    /// Convenience non-guard check matching prior callers.
    pub fn check_or_wait(
        &self,
        caller: IoctlCaller,
        creates_gpu_state: bool,
    ) -> Result<(), PassthroughError> {
        let _guard =
            self.enter_operation(caller == IoctlCaller::CheckpointHelper, creates_gpu_state)?;
        Ok(())
    }
}
