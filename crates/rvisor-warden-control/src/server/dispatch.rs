//! Incoming control message dispatch and command admission.

use std::sync::atomic::Ordering;
use std::time::Instant;

use rvisor_protocol::{FrameHeader, RuntimeControlMessage};

use crate::error::error_codes;
use crate::lease::LeaseFence;

use super::state::{ClientConn, LifecycleState, Shared};
use super::{CommandWaker, ControlCommand};

/// Handle one decoded client message. Returns `true` to keep the connection open,
/// or `false` if writing a reply failed and the connection should close.
pub(super) fn handle_client_message(
    client_id: u64,
    header: FrameHeader,
    msg: RuntimeControlMessage,
    conn: &ClientConn,
    shared: &Shared,
) -> bool {
    let corr_id = header.correlation_id;
    match msg {
        RuntimeControlMessage::QueryStatus => {
            let (status_frame, exited_frame) = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let status = state.lifecycle.status();
                let Ok(status_frame) = RuntimeControlMessage::Status(status).encode_frame(corr_id)
                else {
                    return false;
                };

                // If the warden already exited, also deliver the recorded ExitRecord once on
                // this connection so a reconnecting worker receives it cleanly without polling.
                let exited_frame = if let LifecycleState::Exited { record } = state.lifecycle
                    && let Some(entry) = state.clients.get_mut(&client_id)
                    && !entry.exited_sent
                {
                    entry.exited_sent = true;
                    RuntimeControlMessage::Exited(record)
                        .encode_frame(corr_id)
                        .ok()
                } else {
                    None
                };

                (status_frame, exited_frame)
            };

            conn.send_frame_then_exited(&status_frame, exited_frame.as_deref())
                .is_ok()
        }
        RuntimeControlMessage::StartColdBoot(start) => begin_start(
            client_id,
            corr_id,
            start.lease_deadline_ms,
            ControlCommand::StartColdBoot(start),
            conn,
            shared,
        ),
        RuntimeControlMessage::StartFromManifest(start) => begin_start(
            client_id,
            corr_id,
            start.lease_deadline_ms,
            ControlCommand::StartFromManifest(start),
            conn,
            shared,
        ),
        RuntimeControlMessage::Exec(request) => {
            admit_command(shared, conn, corr_id, || ControlCommand::Exec {
                request,
                admitted_at: Instant::now(),
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::Snapshot(request) => {
            admit_command(shared, conn, corr_id, || ControlCommand::Snapshot {
                request,
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::NotifyMaintenance(notice) => {
            admit_command_inner(shared, conn, corr_id, true, || {
                ControlCommand::NotifyMaintenance {
                    notice,
                    client_id,
                    correlation_id: corr_id,
                }
            })
        }
        RuntimeControlMessage::ExecStart(request) => {
            admit_command(shared, conn, corr_id, || ControlCommand::ExecStart {
                request,
                admitted_at: Instant::now(),
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::ExecPoll { exec_id } => {
            admit_command(shared, conn, corr_id, || ControlCommand::ExecPoll {
                exec_id,
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::ExecOutput {
            exec_id,
            stdout_offset,
            stderr_offset,
            max_bytes,
        } => admit_command(shared, conn, corr_id, || ControlCommand::ExecOutput {
            exec_id,
            stdout_offset,
            stderr_offset,
            max_bytes,
            client_id,
            correlation_id: corr_id,
        }),
        RuntimeControlMessage::ExecKill { exec_id, signo } => {
            admit_command(shared, conn, corr_id, || ControlCommand::ExecKill {
                exec_id,
                signo,
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::ExecSubscribe {
            exec_id,
            stdout_offset,
            stderr_offset,
        } => admit_command(shared, conn, corr_id, || ControlCommand::ExecSubscribe {
            exec_id,
            stdout_offset,
            stderr_offset,
            client_id,
            correlation_id: corr_id,
        }),
        RuntimeControlMessage::FsRequest(request) => {
            admit_command(shared, conn, corr_id, || ControlCommand::FsRequest {
                request,
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::FsWriteChunk {
            stream_id,
            data,
            finish,
        } => admit_command(shared, conn, corr_id, || ControlCommand::FsWriteChunk {
            stream_id,
            data,
            finish,
            client_id,
            correlation_id: corr_id,
        }),
        RuntimeControlMessage::FsWriteAbort { stream_id } => {
            admit_command(shared, conn, corr_id, || ControlCommand::FsWriteAbort {
                stream_id,
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::FsWatchClose { watch_id } => {
            admit_command(shared, conn, corr_id, || ControlCommand::FsWatchClose {
                watch_id,
                client_id,
                correlation_id: corr_id,
            })
        }
        RuntimeControlMessage::Terminate(term) => {
            let (already_exited, waker) = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.lifecycle {
                    LifecycleState::Exited { record } => {
                        if let Some(entry) = state.clients.get_mut(&client_id) {
                            entry.exited_sent = true;
                        }
                        (Some(record), None)
                    }
                    LifecycleState::Idle
                    | LifecycleState::Starting { .. }
                    | LifecycleState::Running => {
                        state.last_terminate_corr_id = Some(corr_id);
                        shared.terminate_requested.store(true, Ordering::Release);
                        let sent = state
                            .cmd_tx
                            .as_ref()
                            .is_some_and(|tx| tx.send(ControlCommand::Terminate(term)).is_ok());
                        let waker = sent.then(|| state.command_waker.clone()).flatten();
                        (None, waker)
                    }
                }
            };
            if let Some(waker) = waker {
                waker();
            }
            match already_exited {
                None => true,
                Some(record) => match RuntimeControlMessage::Exited(record).encode_frame(corr_id) {
                    Ok(frame) => conn.send_exited_frame(&frame).is_ok(),
                    Err(_) => false,
                },
            }
        }
        RuntimeControlMessage::Hello {
            min_protocol_version,
            max_protocol_version,
        } => match rvisor_protocol::negotiate_protocol_version(
            min_protocol_version,
            max_protocol_version,
        ) {
            Some(negotiated_protocol_version) => {
                let ack = RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version,
                };
                let Ok(ack_frame) =
                    ack.encode_frame_with_version(negotiated_protocol_version, corr_id)
                else {
                    return false;
                };
                conn.send_frame(&ack_frame).is_ok()
            }
            None => conn
                .send_error(
                    corr_id,
                    error_codes::UNEXPECTED_MESSAGE,
                    "no mutually supported protocol version",
                )
                .is_ok(),
        },
        RuntimeControlMessage::RenewLease { lease_deadline_ms } => {
            let reply = {
                let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.lifecycle {
                    LifecycleState::Starting { .. } | LifecycleState::Running => {
                        let now = Instant::now();
                        state.lease_fence = Some(match state.lease_fence {
                            Some(cur) => cur.extend_monotonic_at(now, lease_deadline_ms),
                            None => LeaseFence::from_instant_and_ms(now, lease_deadline_ms),
                        });
                        RuntimeControlMessage::RenewLeaseAck
                            .encode_frame_with_version(header.version, corr_id)
                            .ok()
                    }
                    LifecycleState::Idle | LifecycleState::Exited { .. } => None,
                }
            };
            match reply {
                Some(frame) => conn.send_frame(&frame).is_ok(),
                None => conn
                    .send_error(
                        corr_id,
                        error_codes::INVALID_STATE,
                        "cannot renew lease when warden is not running",
                    )
                    .is_ok(),
            }
        }
        RuntimeControlMessage::ConsoleResize { rows, cols } => {
            let waker = {
                let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                let sent = matches!(
                    state.lifecycle,
                    LifecycleState::Starting { .. } | LifecycleState::Running
                ) && state.cmd_tx.as_ref().is_some_and(|tx| {
                    tx.send(ControlCommand::ConsoleResize { rows, cols })
                        .is_ok()
                });
                sent.then(|| state.command_waker.clone()).flatten()
            };
            if let Some(waker) = waker {
                waker();
            }
            true
        }
        RuntimeControlMessage::ExecResult(_)
        | RuntimeControlMessage::HelloAck { .. }
        | RuntimeControlMessage::RenewLeaseAck
        | RuntimeControlMessage::SnapshotCommitted(_)
        | RuntimeControlMessage::Ready
        | RuntimeControlMessage::GuestReady
        | RuntimeControlMessage::Status(_)
        | RuntimeControlMessage::Exited(_)
        | RuntimeControlMessage::Error { .. }
        | RuntimeControlMessage::NotifyMaintenanceAck
        | RuntimeControlMessage::ExecStarted { .. }
        | RuntimeControlMessage::ExecStatus(_)
        | RuntimeControlMessage::ExecOutputSlice(_)
        | RuntimeControlMessage::ExecKillAck
        | RuntimeControlMessage::ExecStreamEvent(_)
        | RuntimeControlMessage::FsResponse(_)
        | RuntimeControlMessage::FsDataChunk { .. }
        | RuntimeControlMessage::FsWatchEvent(_) => conn
            .send_error(
                corr_id,
                error_codes::UNEXPECTED_MESSAGE,
                "unexpected server-only control message from client",
            )
            .is_ok(),
        RuntimeControlMessage::AgentInfo { .. }
        | RuntimeControlMessage::Quiesce { .. }
        | RuntimeControlMessage::Quiesced
        | RuntimeControlMessage::Lifecycle { .. }
        | RuntimeControlMessage::LifecycleAck => conn
            .send_error(
                corr_id,
                error_codes::UNEXPECTED_MESSAGE,
                "unsupported guest agent control message",
            )
            .is_ok(),
    }
}

fn admit_command(
    shared: &Shared,
    conn: &ClientConn,
    corr_id: u64,
    command: impl FnOnce() -> ControlCommand,
) -> bool {
    admit_command_inner(shared, conn, corr_id, false, command)
}

fn admit_command_inner(
    shared: &Shared,
    conn: &ClientConn,
    corr_id: u64,
    allow_when_admission_closed: bool,
    command: impl FnOnce() -> ControlCommand,
) -> bool {
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let (code, message) = if !matches!(state.lifecycle, LifecycleState::Running)
        || (state.admission_closed && !allow_when_admission_closed)
    {
        (
            error_codes::INVALID_STATE,
            "command requires a running sandbox with open admission",
        )
    } else if let Some(tx) = &state.cmd_tx {
        if state.pending_commands >= shared.config.max_pending_commands {
            (
                error_codes::COMMAND_QUEUE_FULL,
                "runtime command queue is full",
            )
        } else if tx.send(command()).is_ok() {
            state.pending_commands += 1;
            let waker = state.command_waker.clone();
            drop(state);
            if let Some(waker) = waker {
                waker();
            }
            return true;
        } else {
            (
                error_codes::INVALID_STATE,
                "warden runtime command receiver closed",
            )
        }
    } else {
        (
            error_codes::INVALID_STATE,
            "warden control server is shutting down",
        )
    };
    drop(state);
    conn.send_error(corr_id, code, message).is_ok()
}

/// Move an `Idle` warden to `Starting` and hand `command` to the runtime.
fn begin_start(
    client_id: u64,
    corr_id: u64,
    lease_deadline_ms: u64,
    command: ControlCommand,
    conn: &ClientConn,
    shared: &Shared,
) -> bool {
    let (err_msg, waker): (Option<&'static str>, Option<CommandWaker>) = {
        let mut guard = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut *guard;
        match state.lifecycle {
            LifecycleState::Idle => {
                if let Some(tx) = state.cmd_tx.as_ref() {
                    state.lifecycle = LifecycleState::Starting {
                        start_client_id: client_id,
                        start_correlation_id: corr_id,
                    };
                    state.lease_fence = Some(LeaseFence::from_duration_ms(lease_deadline_ms));

                    if tx.send(command).is_err() {
                        state.lifecycle = LifecycleState::Idle;
                        state.lease_fence = None;
                        (Some("warden runtime command receiver closed"), None)
                    } else {
                        (None, state.command_waker.clone())
                    }
                } else {
                    (Some("warden control server is shutting down"), None)
                }
            }
            LifecycleState::Starting { .. } | LifecycleState::Running => {
                (Some("warden already started"), None)
            }
            LifecycleState::Exited { .. } => (Some("warden already exited"), None),
        }
    };
    if let Some(waker) = waker {
        waker();
    }
    match err_msg {
        None => true,
        Some(msg) => conn
            .send_error(corr_id, error_codes::INVALID_STATE, msg)
            .is_ok(),
    }
}
