//! Managed streaming/background guest exec handle control-socket dispatch (`#2894`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_protocol::{
    MAX_EXEC_ERROR_LEN, MAX_EXEC_OUTPUT_BYTES, MAX_EXEC_STREAM_CHUNK_BYTES, RuntimeControlMessage,
    RuntimeExecOutputSlice, RuntimeExecStart, RuntimeExecState, RuntimeExecStatus,
    RuntimeExecStreamEvent, RuntimeExecStreamKind,
};
use rvisor_warden_control::ControlHandle;

use crate::exec::{
    ExecError, ExecId, ExecOutputSlice, ExecOutputStream, ExecStartOptions, ExecState, ExecStatus,
    ExecStreamEvent, ExecStreamReceiver,
};
use crate::runtime::RunningSandbox;

use super::{
    ClientReply, ConcurrencySlotGuard, MAX_WAVE3_ERROR_BYTES, Wave3ControlState, errno_code,
    send_unary_reply, truncate_error, try_acquire_slot,
};

/// Maximum concurrent `warden-exec-stream` forwarder threads per sandbox.
pub(crate) const MAX_ACTIVE_EXEC_STREAMS: usize = 64;

/// Poll interval used by `warden-exec-stream` forwarder threads so shutdown
/// signals are observed promptly without blocking teardown.
const EXEC_STREAM_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Resolve wire `max_bytes` for `ExecOutput`: `0` requests the protocol default
/// (`MAX_EXEC_OUTPUT_BYTES`), matching `rvisor-infra-api` and `rvisor-guest`.
#[inline]
pub(crate) fn effective_exec_output_max_bytes(max_bytes: u32) -> usize {
    if max_bytes == 0 {
        MAX_EXEC_OUTPUT_BYTES
    } else {
        (max_bytes as usize).min(MAX_EXEC_OUTPUT_BYTES)
    }
}

/// Map an [`ExecError`] to the negative POSIX errno expected by `rvisor-worker`.
pub(crate) fn exec_error_code(err: &ExecError) -> i32 {
    match err {
        ExecError::NotFound(_) => errno_code(Errno::ENOENT),
        ExecError::InvalidArgument(_) => errno_code(Errno::EINVAL),
        ExecError::TooManyActive | ExecError::Busy => errno_code(Errno::EBUSY),
        ExecError::SandboxExited => errno_code(Errno::ESRCH),
        ExecError::TimedOut => errno_code(Errno::ETIMEDOUT),
        ExecError::Errno(e) => errno_code(*e),
    }
}

/// Build [`ExecStartOptions`] from a wire [`RuntimeExecStart`] request.
pub(crate) fn build_start_options(request: &RuntimeExecStart) -> ExecStartOptions {
    let default_opts = ExecStartOptions::default();
    let max_output_buffer_bytes = if request.max_output_buffer_bytes == 0 {
        default_opts.max_output_buffer_bytes
    } else {
        request.max_output_buffer_bytes as usize
    };
    let timeout = if request.detached {
        None
    } else {
        Some(Duration::from_millis(request.exec.timeout_ms))
    };
    ExecStartOptions {
        max_output_buffer_bytes,
        detached: request.detached,
        timeout,
    }
}

pub(crate) fn convert_exec_state(state: ExecState) -> RuntimeExecState {
    match state {
        ExecState::Running { pid } => RuntimeExecState::Running { pid },
        ExecState::Exited { exit_code, signal } => RuntimeExecState::Exited { exit_code, signal },
        ExecState::Failed { code, message } => RuntimeExecState::Failed {
            code,
            message: truncate_error(&message, MAX_EXEC_ERROR_LEN),
        },
    }
}

pub(crate) fn convert_exec_status(status: ExecStatus) -> RuntimeExecStatus {
    RuntimeExecStatus {
        exec_id: status.id.as_u64(),
        state: convert_exec_state(status.state),
        stdout_bytes: status.stdout_bytes,
        stderr_bytes: status.stderr_bytes,
        stdout_dropped_bytes: status.stdout_dropped_bytes,
        stderr_dropped_bytes: status.stderr_dropped_bytes,
    }
}

pub(crate) fn convert_exec_output_slice(
    exec_id: u64,
    slice: ExecOutputSlice,
) -> RuntimeExecOutputSlice {
    RuntimeExecOutputSlice {
        exec_id,
        stdout: slice.stdout,
        stdout_offset: slice.stdout_offset,
        stdout_next_offset: slice.stdout_next_offset,
        stderr: slice.stderr,
        stderr_offset: slice.stderr_offset,
        stderr_next_offset: slice.stderr_next_offset,
        done: slice.done,
    }
}

#[inline]
pub(crate) const fn convert_stream_kind(stream: ExecOutputStream) -> RuntimeExecStreamKind {
    match stream {
        ExecOutputStream::Stdout => RuntimeExecStreamKind::Stdout,
        ExecOutputStream::Stderr => RuntimeExecStreamKind::Stderr,
    }
}

pub(crate) fn convert_stream_events(
    exec_id: u64,
    ev: ExecStreamEvent,
    out: &mut Vec<RuntimeExecStreamEvent>,
) -> bool {
    match ev {
        ExecStreamEvent::Chunk {
            stream,
            offset,
            data,
        } => {
            let wire_stream = convert_stream_kind(stream);
            if data.len() <= MAX_EXEC_STREAM_CHUNK_BYTES {
                out.push(RuntimeExecStreamEvent::Chunk {
                    exec_id,
                    stream: wire_stream,
                    offset,
                    data,
                });
            } else {
                let mut cur_off = offset;
                for part in data.chunks(MAX_EXEC_STREAM_CHUNK_BYTES) {
                    out.push(RuntimeExecStreamEvent::Chunk {
                        exec_id,
                        stream: wire_stream,
                        offset: cur_off,
                        data: part.to_vec(),
                    });
                    cur_off = cur_off.saturating_add(part.len() as u64);
                }
            }
            false
        }
        ExecStreamEvent::Truncated {
            stream,
            dropped_until,
        } => {
            out.push(RuntimeExecStreamEvent::Truncated {
                exec_id,
                stream: convert_stream_kind(stream),
                dropped_until,
            });
            false
        }
        ExecStreamEvent::Exited { exit_code, signal } => {
            out.push(RuntimeExecStreamEvent::Done {
                exec_id,
                state: RuntimeExecState::Exited { exit_code, signal },
            });
            true
        }
        ExecStreamEvent::Failed { code, message } => {
            out.push(RuntimeExecStreamEvent::Done {
                exec_id,
                state: RuntimeExecState::Failed {
                    code,
                    message: truncate_error(&message, MAX_EXEC_ERROR_LEN),
                },
            });
            true
        }
    }
}

fn reply_exec_error(server: &ControlHandle, client_id: u64, correlation_id: u64, err: &ExecError) {
    let _ = server.reply_error(
        client_id,
        correlation_id,
        exec_error_code(err),
        truncate_error(&err.to_string(), MAX_WAVE3_ERROR_BYTES),
    );
}

#[allow(clippy::too_many_arguments)]
fn spawn_stream_forwarder(
    state: &mut Wave3ControlState,
    slot: ConcurrencySlotGuard,
    server: ControlHandle,
    exec_id: u64,
    client_id: u64,
    correlation_id: u64,
    mut rx: ExecStreamReceiver,
) -> Result<(), std::io::Error> {
    let shutdown = Arc::clone(&state.shutdown);
    let handle = thread::Builder::new()
        .name("warden-exec-stream".into())
        .spawn(move || {
            let _slot = slot;
            forward_exec_stream(
                &server,
                &shutdown,
                exec_id,
                client_id,
                correlation_id,
                &mut rx,
            );
        })?;
    state.push_bg_thread(handle);
    Ok(())
}

fn forward_exec_stream(
    server: &ControlHandle,
    shutdown: &AtomicBool,
    exec_id: u64,
    client_id: u64,
    correlation_id: u64,
    rx: &mut ExecStreamReceiver,
) {
    let mut wire_events = Vec::with_capacity(2);
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match rx.recv_timeout(EXEC_STREAM_POLL_INTERVAL) {
            Ok(ev) => {
                wire_events.clear();
                let is_done = convert_stream_events(exec_id, ev, &mut wire_events);
                for wire_ev in wire_events.drain(..) {
                    let sent = server.send_client_message(
                        client_id,
                        correlation_id,
                        &RuntimeControlMessage::ExecStreamEvent(wire_ev),
                    );
                    if !matches!(sent, Ok(true)) {
                        return;
                    }
                }
                if is_done {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if !server.is_client_connected(client_id) {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

pub(crate) fn handle_exec_start(
    sandbox: &RunningSandbox,
    server: &ControlHandle,
    state: &mut Wave3ControlState,
    request: RuntimeExecStart,
    client_id: u64,
    correlation_id: u64,
) {
    let opts = build_start_options(&request);
    let want_stream = request.stream;
    let stream_slot = if want_stream {
        match try_acquire_slot(&state.active_exec_streams, MAX_ACTIVE_EXEC_STREAMS) {
            Some(slot) => Some(slot),
            None => {
                let _ = server.reply_error(
                    client_id,
                    correlation_id,
                    errno_code(Errno::EBUSY),
                    "too many active exec output streams",
                );
                return;
            }
        }
    } else {
        None
    };
    match sandbox.exec_manager().start(request.exec, opts) {
        Ok(handle) => {
            let exec_id = handle.id().as_u64();
            let pid = match handle.poll() {
                Ok(status) => match status.state {
                    ExecState::Running { pid } => pid,
                    _ => 0,
                },
                Err(_) => 0,
            };
            // Subscribe before replying `ExecStarted` so zero output bytes are lost.
            let stream_rx = if want_stream {
                Some(handle.stream(0, 0))
            } else {
                None
            };
            let sent = server.send_client_message(
                client_id,
                correlation_id,
                &RuntimeControlMessage::ExecStarted { exec_id, pid },
            );
            if let (Some(slot), Some(rx_res)) = (stream_slot, stream_rx)
                && matches!(sent, Ok(true))
            {
                match rx_res {
                    Ok(rx) => {
                        if let Err(err) = spawn_stream_forwarder(
                            state,
                            slot,
                            server.clone(),
                            exec_id,
                            client_id,
                            correlation_id,
                            rx,
                        ) {
                            let done = RuntimeExecStreamEvent::Done {
                                exec_id,
                                state: RuntimeExecState::Failed {
                                    code: errno_code(Errno::EAGAIN),
                                    message: truncate_error(
                                        &format!("failed to spawn exec stream thread: {err}"),
                                        MAX_EXEC_ERROR_LEN,
                                    ),
                                },
                            };
                            let _ = server.send_client_message(
                                client_id,
                                correlation_id,
                                &RuntimeControlMessage::ExecStreamEvent(done),
                            );
                        }
                    }
                    Err(err) => {
                        let done = RuntimeExecStreamEvent::Done {
                            exec_id,
                            state: RuntimeExecState::Failed {
                                code: exec_error_code(&err),
                                message: truncate_error(&err.to_string(), MAX_EXEC_ERROR_LEN),
                            },
                        };
                        let _ = server.send_client_message(
                            client_id,
                            correlation_id,
                            &RuntimeControlMessage::ExecStreamEvent(done),
                        );
                    }
                }
            }
        }
        Err(err) => reply_exec_error(server, client_id, correlation_id, &err),
    }
}

pub(crate) fn handle_exec_poll(
    sandbox: &RunningSandbox,
    server: &ControlHandle,
    exec_id: u64,
    client_id: u64,
    correlation_id: u64,
) {
    match sandbox.exec_manager().poll(ExecId::new(exec_id)) {
        Ok(status) => {
            send_unary_reply(
                server,
                client_id,
                correlation_id,
                &RuntimeControlMessage::ExecStatus(convert_exec_status(status)),
            );
        }
        Err(err) => reply_exec_error(server, client_id, correlation_id, &err),
    }
}

pub(crate) fn handle_exec_output(
    sandbox: &RunningSandbox,
    server: &ControlHandle,
    exec_id: u64,
    stdout_offset: u64,
    stderr_offset: u64,
    max_bytes: u32,
    reply: ClientReply,
) {
    let clamped = effective_exec_output_max_bytes(max_bytes);
    match sandbox
        .exec_manager()
        .output(ExecId::new(exec_id), stdout_offset, stderr_offset, clamped)
    {
        Ok(slice) => {
            send_unary_reply(
                server,
                reply.client_id,
                reply.correlation_id,
                &RuntimeControlMessage::ExecOutputSlice(convert_exec_output_slice(exec_id, slice)),
            );
        }
        Err(err) => reply_exec_error(server, reply.client_id, reply.correlation_id, &err),
    }
}

pub(crate) fn handle_exec_kill(
    sandbox: &RunningSandbox,
    server: &ControlHandle,
    exec_id: u64,
    signo: i32,
    client_id: u64,
    correlation_id: u64,
) {
    match sandbox.exec_manager().kill(ExecId::new(exec_id), signo) {
        Ok(()) => {
            let _ = server.send_client_message(
                client_id,
                correlation_id,
                &RuntimeControlMessage::ExecKillAck,
            );
        }
        Err(err) => reply_exec_error(server, client_id, correlation_id, &err),
    }
}

pub(crate) fn handle_exec_subscribe(
    sandbox: &RunningSandbox,
    server: &ControlHandle,
    state: &mut Wave3ControlState,
    exec_id: u64,
    stdout_offset: u64,
    stderr_offset: u64,
    reply: ClientReply,
) {
    let Some(slot) = try_acquire_slot(&state.active_exec_streams, MAX_ACTIVE_EXEC_STREAMS) else {
        let _ = server.reply_error(
            reply.client_id,
            reply.correlation_id,
            errno_code(Errno::EBUSY),
            "too many active exec output streams",
        );
        return;
    };
    match sandbox.exec_manager().subscribe_stream(
        ExecId::new(exec_id),
        stdout_offset,
        stderr_offset,
    ) {
        Ok(rx) => {
            if let Err(err) = spawn_stream_forwarder(
                state,
                slot,
                server.clone(),
                exec_id,
                reply.client_id,
                reply.correlation_id,
                rx,
            ) {
                let _ = server.reply_error(
                    reply.client_id,
                    reply.correlation_id,
                    errno_code(Errno::EAGAIN),
                    truncate_error(
                        &format!("failed to spawn exec stream thread: {err}"),
                        MAX_WAVE3_ERROR_BYTES,
                    ),
                );
            }
        }
        Err(err) => reply_exec_error(server, reply.client_id, reply.correlation_id, &err),
    }
}
