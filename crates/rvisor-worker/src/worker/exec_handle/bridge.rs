//! Dedicated warden control-socket RPC and streaming relay for managed exec handles.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    PROTOCOL_VERSION, RuntimeControlMessage as Msg, RuntimeExecState, RuntimeExecStreamEvent,
    WorkerExecHandleOp, WorkerExecHandleResult, WorkerMessage,
};
use rvisor_warden_control::error_codes;

use crate::supervisor::SandboxControl;
use crate::wire::{
    FrameRead, FrameWriter, WardenFrameReader, write_warden_frame, write_warden_frame_with_version,
};

use super::super::WorkerShared;
use super::{Placement, error_result, send_response};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const UNARY_OP_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_OBSERVE_WAIT: Duration =
    crate::supervisor::EXIT_JOURNAL_GRACE_WAIT.saturating_add(Duration::from_millis(300));

fn control_errno(code: i32) -> i32 {
    match code {
        error_codes::TOO_MANY_CLIENTS | error_codes::COMMAND_QUEUE_FULL => -16,
        error_codes::READ_TIMEOUT => -110,
        error_codes::INVALID_STATE => -3,
        error_codes::UNEXPECTED_MESSAGE | error_codes::MALFORMED_FRAME => -95,
        error_codes::PAYLOAD_TOO_LARGE => -7,
        _ => -5,
    }
}

/// Preserve negative POSIX errnos from exec handle operations (e.g. `-2` ENOENT,
/// `-22` EINVAL, `-95` EOPNOTSUPP) while mapping warden-control busy codes (`-6`/`-7`)
/// to `-16` (EBUSY).
fn exec_op_errno(code: i32) -> i32 {
    match code {
        error_codes::TOO_MANY_CLIENTS | error_codes::COMMAND_QUEUE_FULL => -16,
        other => other,
    }
}

fn transport_error(err: io::Error) -> WorkerExecHandleResult {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            error_result(-110, "warden exec handle control timed out")
        }
        _ => error_result(-5, format!("warden exec handle control: {err}")),
    }
}

fn classify_disconnect(
    check_placement: &impl Fn() -> Result<(), WorkerExecHandleResult>,
    control: &SandboxControl,
    fallback: WorkerExecHandleResult,
) -> WorkerExecHandleResult {
    if let Err(err) = check_placement() {
        return err;
    }
    if control.wait_exited(EXIT_OBSERVE_WAIT).is_some() {
        return error_result(-3, "sandbox exited");
    }
    fallback
}

fn connect_and_hello(
    path: &Path,
    check_placement: &impl Fn() -> Result<(), WorkerExecHandleResult>,
    control: &SandboxControl,
) -> Result<(UnixStream, WardenFrameReader, u16), WorkerExecHandleResult> {
    let mut stream = crate::net::connect_by(path, Instant::now() + CONTROL_TIMEOUT)
        .map_err(|err| classify_disconnect(check_placement, control, transport_error(err)))?;
    stream
        .set_write_timeout(Some(CONTROL_TIMEOUT))
        .map_err(transport_error)?;
    stream
        .set_read_timeout(Some(POLL_INTERVAL))
        .map_err(transport_error)?;
    let mut reader = WardenFrameReader::new();
    let hello = Msg::Hello {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
    };
    write_warden_frame(&mut stream, &hello, 1)
        .map_err(|err| classify_disconnect(check_placement, control, transport_error(err)))?;
    let reply = read_response(
        &mut reader,
        &mut stream,
        1,
        CONTROL_TIMEOUT,
        check_placement,
        control,
        control_errno,
    )?;
    let Msg::HelloAck {
        negotiated_protocol_version: version,
    } = reply
    else {
        return Err(error_result(
            -95,
            "warden does not support exec handle negotiation",
        ));
    };
    if version != PROTOCOL_VERSION {
        return Err(error_result(-95, "warden does not support exec handle"));
    }
    check_placement()?;
    Ok((stream, reader, version))
}

fn read_response(
    reader: &mut WardenFrameReader,
    stream: &mut UnixStream,
    correlation: u64,
    timeout: Duration,
    check_placement: &impl Fn() -> Result<(), WorkerExecHandleResult>,
    control: &SandboxControl,
    map_err_code: fn(i32) -> i32,
) -> Result<Msg, WorkerExecHandleResult> {
    let started = Instant::now();
    loop {
        if started.elapsed() >= timeout {
            return Err(error_result(-110, "warden exec handle control timed out"));
        }
        let read = match reader.read_next(stream) {
            Ok(frame) => frame,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(transport_error(err));
            }
            Err(err) => {
                return Err(classify_disconnect(
                    check_placement,
                    control,
                    transport_error(err),
                ));
            }
        };
        match read {
            FrameRead::Eof => {
                return Err(classify_disconnect(
                    check_placement,
                    control,
                    error_result(-5, "warden disconnected during exec handle op"),
                ));
            }
            FrameRead::Timeout => check_placement()?,
            FrameRead::Frame(_, Msg::Exited(_)) => {
                return Err(error_result(-3, "sandbox exited"));
            }
            FrameRead::Frame(_, Msg::Ready | Msg::GuestReady | Msg::AgentInfo { .. }) => continue,
            FrameRead::Frame(hdr, Msg::Error { code, message })
                if hdr.correlation_id == correlation || hdr.correlation_id == 0 =>
            {
                return Err(error_result(map_err_code(code), message));
            }
            FrameRead::Frame(hdr, msg) if hdr.correlation_id == correlation => return Ok(msg),
            FrameRead::Frame(_, _) => continue,
        }
    }
}

pub(super) fn run_unary(
    shared: &WorkerShared,
    placement: Placement,
    path: PathBuf,
    control: Arc<SandboxControl>,
    op: WorkerExecHandleOp,
) -> WorkerExecHandleResult {
    let check_placement = || placement.check(shared);
    let (mut stream, mut reader, version) =
        match connect_and_hello(&path, &check_placement, &control) {
            Ok(v) => v,
            Err(err) => return err,
        };

    let warden_msg = match op {
        WorkerExecHandleOp::Start(start) => Msg::ExecStart(start),
        WorkerExecHandleOp::Poll { exec_id } => Msg::ExecPoll { exec_id },
        WorkerExecHandleOp::Output {
            exec_id,
            stdout_offset,
            stderr_offset,
            max_bytes,
        } => Msg::ExecOutput {
            exec_id,
            stdout_offset,
            stderr_offset,
            max_bytes,
        },
        WorkerExecHandleOp::Kill { exec_id, signo } => Msg::ExecKill { exec_id, signo },
        WorkerExecHandleOp::Subscribe { .. } => {
            return error_result(-22, "subscribe is handled on the streaming path");
        }
    };

    if let Err(err) = write_warden_frame_with_version(&mut stream, version, &warden_msg, 2) {
        return classify_disconnect(&check_placement, &control, transport_error(err));
    }

    let reply = match read_response(
        &mut reader,
        &mut stream,
        2,
        UNARY_OP_TIMEOUT,
        &check_placement,
        &control,
        exec_op_errno,
    ) {
        Ok(msg) => msg,
        Err(err) => return err,
    };

    match (warden_msg, reply) {
        (Msg::ExecStart(_), Msg::ExecStarted { exec_id, pid }) => {
            WorkerExecHandleResult::Started { exec_id, pid }
        }
        (Msg::ExecPoll { .. }, Msg::ExecStatus(status)) => WorkerExecHandleResult::Status(status),
        (Msg::ExecOutput { .. }, Msg::ExecOutputSlice(slice)) => {
            WorkerExecHandleResult::Output(slice)
        }
        (Msg::ExecKill { .. }, Msg::ExecKillAck) => WorkerExecHandleResult::KillAck,
        _ => error_result(-5, "unexpected warden exec handle reply"),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_subscribe(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    placement: Placement,
    path: PathBuf,
    control: Arc<SandboxControl>,
    exec_id: u64,
    stdout_offset: u64,
    stderr_offset: u64,
) -> io::Result<()> {
    let check_placement = || placement.check(shared);
    let (mut stream, mut reader, version) =
        match connect_and_hello(&path, &check_placement, &control) {
            Ok(v) => v,
            Err(err) => return send_response(writer, correlation_id, placement.job_id, err),
        };

    let subscribe_msg = Msg::ExecSubscribe {
        exec_id,
        stdout_offset,
        stderr_offset,
    };
    if let Err(err) = write_warden_frame_with_version(&mut stream, version, &subscribe_msg, 2) {
        let result = classify_disconnect(&check_placement, &control, transport_error(err));
        return send_response(writer, correlation_id, placement.job_id, result);
    }

    send_response(
        writer,
        correlation_id,
        placement.job_id,
        WorkerExecHandleResult::Subscribed,
    )?;

    loop {
        if shared.shutdown.load(Ordering::Acquire) || writer.peer_disconnected() {
            return Ok(());
        }
        match reader.read_next(&mut stream) {
            Ok(FrameRead::Timeout) => {
                if writer.peer_disconnected() {
                    return Ok(());
                }
                if let Err(WorkerExecHandleResult::Error { code, message }) = check_placement() {
                    let done = RuntimeExecStreamEvent::Done {
                        exec_id,
                        state: RuntimeExecState::Failed { code, message },
                    };
                    let _ = writer.send_with_version(
                        PROTOCOL_VERSION,
                        &WorkerMessage::ExecStreamEvent(done),
                        correlation_id,
                    );
                    return Ok(());
                }
            }
            Ok(FrameRead::Eof) => return Ok(()),
            Ok(FrameRead::Frame(_, Msg::Ready | Msg::GuestReady | Msg::AgentInfo { .. })) => {
                continue;
            }
            Ok(FrameRead::Frame(_, Msg::Exited(_))) => {
                let done = RuntimeExecStreamEvent::Done {
                    exec_id,
                    state: RuntimeExecState::Failed {
                        code: -3,
                        message: "sandbox exited".into(),
                    },
                };
                let _ = writer.send_with_version(
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExecStreamEvent(done),
                    correlation_id,
                );
                return Ok(());
            }
            Ok(FrameRead::Frame(hdr, Msg::Error { code, message }))
                if hdr.correlation_id == 2 || hdr.correlation_id == 0 =>
            {
                let done = RuntimeExecStreamEvent::Done {
                    exec_id,
                    state: RuntimeExecState::Failed {
                        code: exec_op_errno(code),
                        message,
                    },
                };
                let _ = writer.send_with_version(
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExecStreamEvent(done),
                    correlation_id,
                );
                return Ok(());
            }
            Ok(FrameRead::Frame(_, Msg::ExecStreamEvent(ev))) => {
                let is_done = matches!(ev, RuntimeExecStreamEvent::Done { .. });
                writer.send_with_version(
                    PROTOCOL_VERSION,
                    &WorkerMessage::ExecStreamEvent(ev),
                    correlation_id,
                )?;
                if is_done {
                    return Ok(());
                }
            }
            Ok(FrameRead::Frame(_, _)) => continue,
            Err(_) => return Ok(()),
        }
    }
}
