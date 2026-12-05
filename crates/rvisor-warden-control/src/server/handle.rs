//! Lifecycle handle (`ControlHandle`) for reporting warden state transitions.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;

use rvisor_protocol::{
    ExitRecord, RuntimeControlMessage, RuntimeExecResult, RuntimeSnapshotCommitted, RuntimeStatus,
};

use crate::error::{ControlError, error_codes};
use crate::lease::LeaseFence;

#[cfg(doc)]
use super::ControlCommand;
use super::rollback::{PendingRollback, RollbackReply, RollbackRequest};
use super::state::{LifecycleState, Shared};
use super::wave4::{Wave4FsDiffCommand, Wave4FsDiffRequest, Wave4FsDiffResult};

/// Cloneable handle for reporting warden lifecycle transitions from any runtime thread.
#[derive(Clone)]
pub struct ControlHandle {
    shared: Arc<Shared>,
}

impl ControlHandle {
    pub(super) fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    /// Return the current [`RuntimeStatus`] (`Idle`, `Running`, or `Exited`).
    pub fn status(&self) -> RuntimeStatus {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lifecycle.status()
    }

    /// Whether a `Terminate` has been accepted, even if its command is still queued.
    /// Takes no lock.
    pub fn terminate_requested(&self) -> bool {
        self.shared.terminate_requested.load(Ordering::Acquire)
    }

    /// Stop admitting new `Exec*`, `Fs*`, and `Snapshot` commands while the runtime drains
    /// before exit (`NotifyMaintenance` remains accepted while `Running`).
    /// Has no effect before Ready or after Exited.
    pub fn close_admission(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(state.lifecycle, LifecycleState::Running) {
            state.admission_closed = true;
        }
    }

    /// Return the recorded [`ExitRecord`] once [`Self::notify_exited`] has been called.
    pub fn exit_record(&self) -> Option<ExitRecord> {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.lifecycle {
            LifecycleState::Exited { record } => Some(record),
            _ => None,
        }
    }

    /// Return the monotonic [`LeaseFence`] anchored when `StartColdBoot` was received.
    pub fn lease_fence(&self) -> Option<LeaseFence> {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.lease_fence
    }

    /// Return the number of currently connected control clients.
    pub fn connected_clients(&self) -> usize {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clients.len()
    }

    /// Return `true` if `client_id` still has an active control connection.
    pub fn is_client_connected(&self, client_id: u64) -> bool {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clients.contains_key(&client_id)
    }

    /// Transition the warden from cold-boot startup to [`RuntimeStatus::Running`] and
    /// reply [`RuntimeControlMessage::Ready`] to the client that sent `StartColdBoot`
    /// (preserving its `correlation_id`).
    pub fn notify_ready(&self) -> Result<(), ControlError> {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (start_client_id, start_correlation_id) = match state.lifecycle {
            LifecycleState::Starting {
                start_client_id,
                start_correlation_id,
            } => (start_client_id, start_correlation_id),
            _ => {
                return Err(ControlError::InvalidState {
                    expected: "Starting",
                    actual: state.lifecycle.status(),
                });
            }
        };

        let frame = RuntimeControlMessage::Ready.encode_frame(start_correlation_id)?;
        state.lifecycle = LifecycleState::Running;

        // Write `Ready` while holding `state` so no later `Status` or `Exited` frame can
        // overtake `Ready` on the starting client's socket.
        if let Some(entry) = state.clients.get(&start_client_id) {
            let _ = entry.conn.send_frame(&frame);
        }

        Ok(())
    }

    /// Report that cold-boot startup failed before reaching [`RuntimeStatus::Running`],
    /// replying [`RuntimeControlMessage::Error`] to the client that sent `StartColdBoot`
    /// (preserving its `correlation_id`) and returning to [`RuntimeStatus::Idle`].
    pub fn notify_start_failed(
        &self,
        code: i32,
        message: impl Into<String>,
    ) -> Result<(), ControlError> {
        let message = message.into();
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let (start_client_id, start_correlation_id) = match state.lifecycle {
            LifecycleState::Starting {
                start_client_id,
                start_correlation_id,
                ..
            } => (start_client_id, start_correlation_id),
            _ => {
                return Err(ControlError::InvalidState {
                    expected: "Starting",
                    actual: state.lifecycle.status(),
                });
            }
        };

        // Encode before mutating state so an invalid error message cannot leave state broken.
        let frame =
            RuntimeControlMessage::Error { code, message }.encode_frame(start_correlation_id)?;
        state.lifecycle = LifecycleState::Idle;
        state.lease_fence = None;
        state.guest_ready = false;

        if let Some(entry) = state.clients.get(&start_client_id) {
            let _ = entry.conn.send_frame(&frame);
        }

        Ok(())
    }

    /// Record that the guest declared application readiness via `/run/rvisor/ready` and
    /// broadcast [`RuntimeControlMessage::GuestReady`] (correlation id `0`) to every
    /// connected client that has sent a frame the server decoded and has not received
    /// it yet. A client that sends its first frame later gets it once, after the answer
    /// the handler writes to that frame. A result that is delivered later (`ExecResult`,
    /// `SnapshotCommitted`, `Exited`) may follow `GuestReady`, on any connection.
    ///
    /// Returns [`ControlError::InvalidState`] if called before [`Self::notify_ready`].
    /// Idempotent while running and a no-op once [`Self::notify_exited`] has run.
    pub fn notify_guest_ready(&self) -> Result<(), ControlError> {
        let (frame, targets) = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.lifecycle {
                LifecycleState::Idle | LifecycleState::Starting { .. } => {
                    return Err(ControlError::InvalidState {
                        expected: "Running",
                        actual: state.lifecycle.status(),
                    });
                }
                LifecycleState::Exited { .. } => return Ok(()),
                LifecycleState::Running => {}
            }
            if state.guest_ready {
                return Ok(());
            }

            let frame: Arc<[u8]> = RuntimeControlMessage::GuestReady.encode_frame(0)?.into();
            state.guest_ready = true;
            if state.shutdown {
                return Ok(());
            }

            let mut targets = Vec::with_capacity(state.clients.len());
            for entry in state.clients.values_mut() {
                if !entry.guest_ready_sent && entry.spoke {
                    entry.guest_ready_sent = true;
                    targets.push(Arc::clone(&entry.conn));
                }
            }
            (frame, targets)
        };

        if targets.is_empty() {
            return Ok(());
        }

        // One writer per client keeps both caller and healthy clients off a stalled peer.
        let mut fallback = Vec::new();
        {
            let mut threads = self
                .shared
                .threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if threads.closed {
                return Ok(());
            }
            for conn in targets {
                let frame = Arc::clone(&frame);
                let writer = Arc::clone(&conn);
                match thread::Builder::new()
                    .name("warden-ctrl-gr".into())
                    .spawn(move || {
                        let _ = writer.send_guest_ready_frame(&frame);
                    }) {
                    Ok(handle) => threads.handles.push(handle),
                    Err(_) => fallback.push(conn),
                }
            }
        }
        for conn in fallback {
            let _ = conn.send_guest_ready_frame(&frame);
        }

        Ok(())
    }

    /// Answer a [`ControlCommand::Snapshot`] on the client connection that asked for it
    /// (a no-op if that client has disconnected).
    pub fn notify_snapshot_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: Result<RuntimeSnapshotCommitted, (i32, String)>,
    ) -> Result<(), ControlError> {
        let msg = match result {
            Ok(committed) => RuntimeControlMessage::SnapshotCommitted(committed),
            Err((code, message)) => RuntimeControlMessage::Error { code, message },
        };
        let frame = msg.encode_frame(correlation_id)?;
        let conn = {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.clients.get(&client_id).map(|e| Arc::clone(&e.conn))
        };
        if let Some(conn) = conn {
            let _ = conn.send_frame(&frame);
        }
        Ok(())
    }

    /// Deliver the guest command's result exclusively to its originating connection.
    pub fn notify_exec_result(
        &self,
        client_id: u64,
        correlation_id: u64,
        result: RuntimeExecResult,
    ) -> Result<(), ControlError> {
        let conn = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clients
            .get(&client_id)
            .map(|e| Arc::clone(&e.conn));
        if let Some(conn) = conn {
            let frame = RuntimeControlMessage::ExecResult(result)
                .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, correlation_id)?;
            let _ = conn.send_frame(&frame);
        }
        Ok(())
    }

    /// Encode and send a [`RuntimeControlMessage`] to a specific connected client.
    ///
    /// Returns `Ok(true)` if the client was connected and the frame was written, or `Ok(false)`
    /// if the client has disconnected or writing failed (allowing streaming producers such as
    /// `ExecStreamEvent`, `FsDataChunk`, and `FsWatchEvent` to stop immediately).
    pub fn send_client_message(
        &self,
        client_id: u64,
        correlation_id: u64,
        msg: &RuntimeControlMessage,
    ) -> Result<bool, ControlError> {
        let frame = msg.encode_frame(correlation_id)?;
        let conn = {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.clients.get(&client_id).map(|e| Arc::clone(&e.conn))
        };
        let Some(conn) = conn else {
            return Ok(false);
        };
        Ok(conn.send_frame(&frame).is_ok())
    }

    /// Reply with [`RuntimeControlMessage::Error`] to a specific connected client.
    ///
    /// Returns `Ok(true)` if delivered, or `Ok(false)` if the client disconnected.
    pub fn reply_error(
        &self,
        client_id: u64,
        correlation_id: u64,
        code: i32,
        message: impl Into<String>,
    ) -> Result<bool, ControlError> {
        self.send_client_message(
            client_id,
            correlation_id,
            &RuntimeControlMessage::Error {
                code,
                message: message.into(),
            },
        )
    }

    /// Acknowledge a [`ControlCommand::NotifyMaintenance`] on its originating connection.
    ///
    /// Returns `Ok(true)` if delivered, or `Ok(false)` if the client disconnected.
    pub fn notify_maintenance_ack(
        &self,
        client_id: u64,
        correlation_id: u64,
    ) -> Result<bool, ControlError> {
        self.send_client_message(
            client_id,
            correlation_id,
            &RuntimeControlMessage::NotifyMaintenanceAck,
        )
    }

    /// Submit a Wave 4 host-side `FsDiff` request to the live warden supervisor loop,
    /// waking `command_waker` and waiting for the result.
    ///
    /// Rejects `Idle`/`Starting` with [`error_codes::INVALID_STATE`] and `Exited` with `-3` (`-ESRCH`).
    pub fn request_fs_diff(
        &self,
        request: Wave4FsDiffRequest,
    ) -> Result<Wave4FsDiffResult, (i32, String)> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let waker = {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return Err((
                    error_codes::INVALID_STATE,
                    "control server shut down".into(),
                ));
            }
            match state.lifecycle {
                LifecycleState::Idle | LifecycleState::Starting { .. } => {
                    return Err((error_codes::INVALID_STATE, "sandbox is not running".into()));
                }
                LifecycleState::Exited { .. } => {
                    return Err((-3, "sandbox has already exited".into()));
                }
                LifecycleState::Running => {}
            }
            if state.admission_closed {
                return Err((
                    error_codes::INVALID_STATE,
                    "sandbox admission closed (draining)".into(),
                ));
            }
            let Some(ref tx) = state.wave4_fs_diff_tx else {
                return Err((
                    error_codes::INVALID_STATE,
                    "control server shut down".into(),
                ));
            };
            if tx.send(Wave4FsDiffCommand { request, reply_tx }).is_err() {
                return Err((-3, "sandbox control loop is gone".into()));
            }
            state.command_waker.clone()
        };
        if let Some(waker) = waker {
            waker();
        }
        reply_rx
            .recv()
            .unwrap_or_else(|_| Err((-3, "sandbox exited before completing fs_diff".into())))
    }

    /// Record the terminal [`ExitRecord`], transition to [`RuntimeStatus::Exited`], and
    /// broadcast [`RuntimeControlMessage::Exited`] to all currently connected clients.
    ///
    /// Calling `notify_exited` after the warden has already exited is an idempotent no-op
    /// that preserves the first recorded [`ExitRecord`].
    pub fn notify_exited(&self, record: ExitRecord) -> Result<(), ControlError> {
        // Validate record encoding before touching shared state.
        let _ = record.encode()?;

        let (frame, targets) = {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(state.lifecycle, LifecycleState::Exited { .. }) {
                return Ok(());
            }

            let corr_id = state.last_terminate_corr_id.unwrap_or(0);
            let frame = RuntimeControlMessage::Exited(record).encode_frame(corr_id)?;
            state.lifecycle = LifecycleState::Exited { record };

            let mut targets = Vec::with_capacity(state.clients.len());
            for entry in state.clients.values_mut() {
                if !entry.exited_sent {
                    entry.exited_sent = true;
                    targets.push(Arc::clone(&entry.conn));
                }
            }
            (frame, targets)
        };

        // Broadcast outside `state` so one stalled client cannot block state queries or peers.
        if targets.len() <= 1 {
            for conn in targets {
                let _ = conn.send_exited_frame(&frame);
            }
        } else {
            let frame = &frame;
            thread::scope(|s| {
                let mut fallback = Vec::new();
                for conn in &targets {
                    if thread::Builder::new()
                        .name("warden-ctrl-exit".into())
                        .spawn_scoped(s, move || {
                            let _ = conn.send_exited_frame(frame);
                        })
                        .is_err()
                    {
                        fallback.push(conn);
                    }
                }
                for conn in fallback {
                    let _ = conn.send_exited_frame(frame);
                }
            });
        }

        Ok(())
    }

    /// Reset `guest_ready` state after an in-place rollback so the restored guest can
    /// report readiness again while the control server remains [`RuntimeStatus::Running`].
    pub fn reset_guest_ready_for_rollback(&self) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(state.lifecycle, LifecycleState::Running) {
            state.guest_ready = false;
            for entry in state.clients.values_mut() {
                entry.guest_ready_sent = false;
            }
        }
    }

    /// Queue an in-place [`RollbackRequest`] onto the live warden supervisor loop and
    /// return a oneshot receiver for its [`RollbackReply`].
    ///
    /// Rejects immediately with `error_codes::INVALID_STATE` when `Idle`/`Starting`,
    /// `-ESRCH` (`-3`) when `Exited` or admission is closed, and `ControlError::Shutdown`
    /// once the server has shut down.
    pub fn submit_rollback(
        &self,
        request: RollbackRequest,
    ) -> Result<mpsc::Receiver<RollbackReply>, ControlError> {
        let (pending, rx) = PendingRollback::new(request);
        let waker = {
            let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return Err(ControlError::Shutdown);
            }
            match state.lifecycle {
                LifecycleState::Idle | LifecycleState::Starting { .. } => {
                    pending.respond(Err((
                        error_codes::INVALID_STATE,
                        "sandbox is not running".into(),
                    )));
                    return Ok(rx);
                }
                LifecycleState::Exited { .. } => {
                    pending.respond(Err((-3, "sandbox has already exited".into())));
                    return Ok(rx);
                }
                LifecycleState::Running => {
                    if state.admission_closed {
                        pending.respond(Err((-3, "sandbox is exiting".into())));
                        return Ok(rx);
                    }
                    let Some(tx) = state.rollback_tx.as_ref() else {
                        return Err(ControlError::Shutdown);
                    };
                    if tx.send(pending).is_err() {
                        return Err(ControlError::Shutdown);
                    }
                    state.command_waker.clone()
                }
            }
        };
        if let Some(waker) = waker {
            waker();
        }
        Ok(rx)
    }
}
