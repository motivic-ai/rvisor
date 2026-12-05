//! Dedicated per-request warden control socket bridge for unary FS ops,
//! streaming file reads/writes, and filesystem watches.

use std::io::{self, ErrorKind};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    FrameHeader, JobId, MAX_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION, RuntimeControlMessage as Msg,
    RuntimeFsRequest, RuntimeFsResponse, WorkerFsOutcome, WorkerFsResponse, WorkerMessage,
};

use crate::supervisor::SandboxControl;
use crate::wire::{
    FrameRead, FrameWriter, WardenFrameReader, write_warden_frame, write_warden_frame_with_version,
};

use super::{FsClientReader, send_error};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const UNARY_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const EXIT_OBSERVE_WAIT: Duration =
    crate::supervisor::EXIT_JOURNAL_GRACE_WAIT.saturating_add(Duration::from_millis(300));

#[derive(Copy, Clone, Eq, PartialEq)]
enum FsOpKind {
    Unary,
    Read,
    Write,
    Watch,
}

impl FsOpKind {
    fn from_request(req: &RuntimeFsRequest) -> Self {
        match req {
            RuntimeFsRequest::Stat { .. }
            | RuntimeFsRequest::Ls { .. }
            | RuntimeFsRequest::Mkdir { .. }
            | RuntimeFsRequest::Rm { .. }
            | RuntimeFsRequest::Mv { .. } => Self::Unary,
            RuntimeFsRequest::Read { .. } => Self::Read,
            RuntimeFsRequest::WriteOpen { .. } => Self::Write,
            RuntimeFsRequest::WatchOpen { .. } => Self::Watch,
        }
    }
}

fn classify_disconnect(
    check_placement: &(impl Fn() -> Result<(), (i32, String)> + Sync),
    control: Option<&SandboxControl>,
    fallback_code: i32,
    fallback_msg: String,
) -> (i32, String) {
    if let Err(err) = check_placement() {
        return err;
    }
    if let Some(ctrl) = control
        && ctrl.wait_exited(EXIT_OBSERVE_WAIT).is_some()
    {
        return (-3, "sandbox exited".to_owned());
    }
    (fallback_code, fallback_msg)
}

fn transport_err(err: io::Error) -> (i32, String) {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            (-110, "warden filesystem control timed out".to_owned())
        }
        _ => (-5, format!("warden filesystem control: {err}")),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn proxy_fs_session<R: FsClientReader>(
    control_socket_path: &Path,
    job_id: JobId,
    request: RuntimeFsRequest,
    client_corr_id: u64,
    writer: &FrameWriter,
    mut client_stream: R,
    shutdown: &AtomicBool,
    check_placement: &(impl Fn() -> Result<(), (i32, String)> + Sync),
    control: Option<&SandboxControl>,
) {
    let op_kind = FsOpKind::from_request(&request);

    let mut warden_stream =
        match crate::net::connect_by(control_socket_path, Instant::now() + CONTROL_TIMEOUT) {
            Ok(s) => s,
            Err(err) => {
                let (code, msg) = transport_err(err);
                let (code, msg) = classify_disconnect(check_placement, control, code, msg);
                send_error(writer, job_id, client_corr_id, code, msg);
                return;
            }
        };
    if let Err(err) = warden_stream
        .set_write_timeout(Some(CONTROL_TIMEOUT))
        .and_then(|()| warden_stream.set_read_timeout(Some(POLL_INTERVAL)))
    {
        let (code, msg) = transport_err(err);
        send_error(writer, job_id, client_corr_id, code, msg);
        return;
    }

    let mut reader = WardenFrameReader::new();
    let hello = Msg::Hello {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
    };
    if let Err(err) = write_warden_frame(&mut warden_stream, &hello, 1) {
        let (code, msg) = transport_err(err);
        let (code, msg) = classify_disconnect(check_placement, control, code, msg);
        send_error(writer, job_id, client_corr_id, code, msg);
        return;
    }

    let version = match wait_correlated_reply(
        &mut reader,
        &mut warden_stream,
        1,
        None,
        CONTROL_TIMEOUT,
        shutdown,
        check_placement,
        control,
    ) {
        Ok(Msg::HelloAck {
            negotiated_protocol_version,
        }) if negotiated_protocol_version == PROTOCOL_VERSION => negotiated_protocol_version,
        Ok(_) => {
            send_error(
                writer,
                job_id,
                client_corr_id,
                -95,
                "warden does not support filesystem protocol negotiation",
            );
            return;
        }
        Err((code, msg)) => {
            send_error(writer, job_id, client_corr_id, code, msg);
            return;
        }
    };

    if let Err((code, msg)) = check_placement() {
        send_error(writer, job_id, client_corr_id, code, msg);
        return;
    }

    if let Err(err) =
        write_warden_frame_with_version(&mut warden_stream, version, &Msg::FsRequest(request), 2)
    {
        let (code, msg) = transport_err(err);
        let (code, msg) = classify_disconnect(check_placement, control, code, msg);
        send_error(writer, job_id, client_corr_id, code, msg);
        return;
    }

    let initial_reply = match wait_correlated_reply(
        &mut reader,
        &mut warden_stream,
        2,
        None,
        UNARY_TIMEOUT,
        shutdown,
        check_placement,
        control,
    ) {
        Ok(msg) => msg,
        Err((code, msg)) => {
            send_error(writer, job_id, client_corr_id, code, msg);
            return;
        }
    };

    let Msg::FsResponse(fs_resp) = initial_reply else {
        send_error(
            writer,
            job_id,
            client_corr_id,
            -5,
            "unexpected warden filesystem reply",
        );
        return;
    };

    match op_kind {
        FsOpKind::Unary => {
            let reply = WorkerMessage::FsResponse(WorkerFsResponse {
                job_id,
                outcome: WorkerFsOutcome::Response(fs_resp),
            });
            let _ = writer.send_with_version(PROTOCOL_VERSION, &reply, client_corr_id);
        }
        FsOpKind::Read => {
            let RuntimeFsResponse::StreamOpened { stream_id } = fs_resp else {
                send_error(
                    writer,
                    job_id,
                    client_corr_id,
                    -5,
                    "expected StreamOpened for filesystem read",
                );
                return;
            };
            let opened = WorkerMessage::FsResponse(WorkerFsResponse {
                job_id,
                outcome: WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened { stream_id }),
            });
            if writer
                .send_with_version(PROTOCOL_VERSION, &opened, client_corr_id)
                .is_err()
            {
                return;
            }
            bridge_read_stream(
                &mut reader,
                &mut warden_stream,
                job_id,
                stream_id,
                client_corr_id,
                writer,
                shutdown,
                check_placement,
                control,
            );
        }
        FsOpKind::Write => {
            let RuntimeFsResponse::StreamOpened { stream_id } = fs_resp else {
                send_error(
                    writer,
                    job_id,
                    client_corr_id,
                    -5,
                    "expected StreamOpened for filesystem write",
                );
                return;
            };
            let opened = WorkerMessage::FsResponse(WorkerFsResponse {
                job_id,
                outcome: WorkerFsOutcome::Response(RuntimeFsResponse::StreamOpened { stream_id }),
            });
            if writer
                .send_with_version(PROTOCOL_VERSION, &opened, client_corr_id)
                .is_err()
            {
                let _ = write_warden_frame_with_version(
                    &mut warden_stream,
                    version,
                    &Msg::FsWriteAbort { stream_id },
                    3,
                );
                return;
            }
            bridge_write_stream(
                &mut reader,
                &mut warden_stream,
                version,
                job_id,
                stream_id,
                client_corr_id,
                writer,
                &mut client_stream,
                shutdown,
                check_placement,
                control,
            );
        }
        FsOpKind::Watch => {
            let RuntimeFsResponse::WatchOpened { watch_id } = fs_resp else {
                send_error(
                    writer,
                    job_id,
                    client_corr_id,
                    -5,
                    "expected WatchOpened for filesystem watch",
                );
                return;
            };
            let opened = WorkerMessage::FsResponse(WorkerFsResponse {
                job_id,
                outcome: WorkerFsOutcome::Response(RuntimeFsResponse::WatchOpened { watch_id }),
            });
            if writer
                .send_with_version(PROTOCOL_VERSION, &opened, client_corr_id)
                .is_err()
            {
                let _ = write_warden_frame_with_version(
                    &mut warden_stream,
                    version,
                    &Msg::FsWatchClose { watch_id },
                    3,
                );
                return;
            }
            bridge_watch_stream(
                &mut reader,
                &mut warden_stream,
                version,
                watch_id,
                client_corr_id,
                writer,
                &mut client_stream,
                shutdown,
                check_placement,
            );
        }
    }
}

/// Wait for a correlated reply on the dedicated warden control socket.
///
/// When `error_corr_floor` is `Some(min_corr)`, any `Msg::Error` carrying a
/// correlation id in `min_corr..=correlation` (in addition to `0`) is returned
/// immediately so an earlier mid-stream chunk error (such as `ENOSPC`) is never
/// masked by a later follow-up error.
#[allow(clippy::too_many_arguments)]
fn wait_correlated_reply(
    reader: &mut WardenFrameReader,
    stream: &mut UnixStream,
    correlation: u64,
    error_corr_floor: Option<u64>,
    timeout: Duration,
    shutdown: &AtomicBool,
    check_placement: &(impl Fn() -> Result<(), (i32, String)> + Sync),
    control: Option<&SandboxControl>,
) -> Result<Msg, (i32, String)> {
    let started = Instant::now();
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Err((-3, "worker shutting down".to_owned()));
        }
        if started.elapsed() >= timeout {
            return Err((-110, "warden filesystem control timed out".to_owned()));
        }
        let read = match reader.read_next(stream) {
            Ok(frame) => frame,
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return Err(transport_err(err));
            }
            Err(err) => {
                let (code, msg) = transport_err(err);
                return Err(classify_disconnect(check_placement, control, code, msg));
            }
        };
        match read {
            FrameRead::Eof => {
                return Err(classify_disconnect(
                    check_placement,
                    control,
                    -5,
                    "warden disconnected during filesystem request".to_owned(),
                ));
            }
            FrameRead::Timeout => check_placement()?,
            FrameRead::Frame(_, Msg::Exited(_)) => {
                return Err((-3, "sandbox exited".to_owned()));
            }
            FrameRead::Frame(_, Msg::Ready | Msg::GuestReady) => continue,
            FrameRead::Frame(hdr, Msg::Error { code, message })
                if hdr.correlation_id == correlation
                    || hdr.correlation_id == 0
                    || error_corr_floor.is_some_and(|min| {
                        hdr.correlation_id >= min && hdr.correlation_id <= correlation
                    }) =>
            {
                return Err((code, message));
            }
            FrameRead::Frame(hdr, msg) if hdr.correlation_id == correlation => return Ok(msg),
            FrameRead::Frame(_, _) => continue,
        }
    }
}

/// Non-blocking drain of any pending warden control frames during a streaming
/// write so mid-stream errors (`ENOSPC`, `EIO`, `Exited`, EOF) abort the upload
/// promptly without filling the Unix socket buffer or getting masked by a later
/// chunk's `"unknown write stream"` error.
fn drain_warden_write_errors(
    reader: &mut WardenFrameReader,
    warden_stream: &mut UnixStream,
    min_corr: u64,
    max_corr: u64,
    check_placement: &(impl Fn() -> Result<(), (i32, String)> + Sync),
    control: Option<&SandboxControl>,
) -> Result<(), (i32, String)> {
    if warden_stream.set_nonblocking(true).is_err() {
        return Ok(());
    }
    let result = loop {
        match reader.read_next(warden_stream) {
            Ok(FrameRead::Timeout) => break Ok(()),
            Ok(FrameRead::Eof) => {
                break Err(classify_disconnect(
                    check_placement,
                    control,
                    -5,
                    "warden disconnected during filesystem write".to_owned(),
                ));
            }
            Ok(FrameRead::Frame(_, Msg::Exited(_))) => {
                break Err((-3, "sandbox exited".to_owned()));
            }
            Ok(FrameRead::Frame(_, Msg::Ready | Msg::GuestReady)) => continue,
            Ok(FrameRead::Frame(hdr, Msg::Error { code, message }))
                if hdr.correlation_id == 0
                    || (hdr.correlation_id >= min_corr && hdr.correlation_id <= max_corr) =>
            {
                break Err((code, message));
            }
            Ok(FrameRead::Frame(_, _)) => continue,
            Err(err) => {
                let (code, msg) = transport_err(err);
                break Err(classify_disconnect(check_placement, control, code, msg));
            }
        }
    };
    let _ = warden_stream.set_nonblocking(false);
    result
}

#[allow(clippy::too_many_arguments)]
fn bridge_read_stream(
    reader: &mut WardenFrameReader,
    warden_stream: &mut UnixStream,
    job_id: JobId,
    stream_id: u64,
    client_corr_id: u64,
    writer: &FrameWriter,
    shutdown: &AtomicBool,
    check_placement: &(impl Fn() -> Result<(), (i32, String)> + Sync),
    control: Option<&SandboxControl>,
) {
    let mut last_activity = Instant::now();
    loop {
        if shutdown.load(Ordering::Acquire) {
            send_error(writer, job_id, client_corr_id, -3, "worker shutting down");
            return;
        }
        if last_activity.elapsed() >= UNARY_TIMEOUT {
            send_error(
                writer,
                job_id,
                client_corr_id,
                -110,
                "warden filesystem read timed out",
            );
            return;
        }
        let read = match reader.read_next(warden_stream) {
            Ok(frame) => frame,
            Err(err) => {
                let (code, msg) = transport_err(err);
                let (code, msg) = classify_disconnect(check_placement, control, code, msg);
                send_error(writer, job_id, client_corr_id, code, msg);
                return;
            }
        };
        match read {
            FrameRead::Timeout => {
                if let Err((code, msg)) = check_placement() {
                    send_error(writer, job_id, client_corr_id, code, msg);
                    return;
                }
            }
            FrameRead::Eof => {
                let (code, msg) = classify_disconnect(
                    check_placement,
                    control,
                    -5,
                    "warden disconnected during filesystem read".to_owned(),
                );
                send_error(writer, job_id, client_corr_id, code, msg);
                return;
            }
            FrameRead::Frame(_, Msg::Exited(_)) => {
                send_error(writer, job_id, client_corr_id, -3, "sandbox exited");
                return;
            }
            FrameRead::Frame(_, Msg::Error { code, message }) => {
                send_error(writer, job_id, client_corr_id, code, message);
                return;
            }
            FrameRead::Frame(
                _,
                Msg::FsDataChunk {
                    stream_id: sid,
                    data,
                    eof,
                },
            ) if sid == stream_id => {
                last_activity = Instant::now();
                let chunk = WorkerMessage::FsDataChunk {
                    stream_id: sid,
                    data,
                    eof,
                };
                if writer
                    .send_with_version(PROTOCOL_VERSION, &chunk, client_corr_id)
                    .is_err()
                {
                    return;
                }
                if eof {
                    return;
                }
            }
            FrameRead::Frame(_, _) => continue,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bridge_write_stream<R: FsClientReader>(
    reader: &mut WardenFrameReader,
    warden_stream: &mut UnixStream,
    version: u16,
    job_id: JobId,
    stream_id: u64,
    client_corr_id: u64,
    writer: &FrameWriter,
    client_stream: &mut R,
    shutdown: &AtomicBool,
    check_placement: &(impl Fn() -> Result<(), (i32, String)> + Sync),
    control: Option<&SandboxControl>,
) {
    let mut last_activity = Instant::now();
    let first_chunk_corr: u64 = 3;
    let mut next_corr: u64 = first_chunk_corr;

    let abort_warden = |ws: &mut UnixStream, corr: u64| {
        let _ =
            write_warden_frame_with_version(ws, version, &Msg::FsWriteAbort { stream_id }, corr);
    };

    loop {
        if shutdown.load(Ordering::Acquire) {
            abort_warden(warden_stream, next_corr);
            send_error(writer, job_id, client_corr_id, -3, "worker shutting down");
            return;
        }
        if let Err((code, msg)) = check_placement() {
            abort_warden(warden_stream, next_corr);
            send_error(writer, job_id, client_corr_id, code, msg);
            return;
        }
        if next_corr > first_chunk_corr
            && let Err((code, msg)) = drain_warden_write_errors(
                reader,
                warden_stream,
                first_chunk_corr,
                next_corr.saturating_sub(1),
                check_placement,
                control,
            )
        {
            send_error(writer, job_id, client_corr_id, code, msg);
            return;
        }
        if last_activity.elapsed() >= WRITE_IDLE_TIMEOUT {
            abort_warden(warden_stream, next_corr);
            send_error(
                writer,
                job_id,
                client_corr_id,
                -110,
                "filesystem write stream timed out",
            );
            return;
        }

        match read_client_frame_poll(client_stream) {
            ClientRead::Timeout => continue,
            ClientRead::Eof | ClientRead::Error => {
                abort_warden(warden_stream, next_corr);
                return;
            }
            ClientRead::Frame(msg) => match *msg {
                WorkerMessage::FsWriteChunk {
                    stream_id: sid,
                    data,
                    finish,
                } if sid == stream_id => {
                    last_activity = Instant::now();
                    let corr = next_corr;
                    next_corr = next_corr.wrapping_add(1);
                    if let Err(err) = write_warden_frame_with_version(
                        warden_stream,
                        version,
                        &Msg::FsWriteChunk {
                            stream_id: sid,
                            data,
                            finish,
                        },
                        corr,
                    ) {
                        if let Err((code, msg)) = drain_warden_write_errors(
                            reader,
                            warden_stream,
                            first_chunk_corr,
                            corr,
                            check_placement,
                            control,
                        ) {
                            send_error(writer, job_id, client_corr_id, code, msg);
                            return;
                        }
                        let (code, msg) = transport_err(err);
                        let (code, msg) = classify_disconnect(check_placement, control, code, msg);
                        send_error(writer, job_id, client_corr_id, code, msg);
                        return;
                    }
                    if finish {
                        match wait_correlated_reply(
                            reader,
                            warden_stream,
                            corr,
                            Some(first_chunk_corr),
                            UNARY_TIMEOUT,
                            shutdown,
                            check_placement,
                            control,
                        ) {
                            Ok(Msg::FsResponse(resp)) => {
                                let reply = WorkerMessage::FsResponse(WorkerFsResponse {
                                    job_id,
                                    outcome: WorkerFsOutcome::Response(resp),
                                });
                                let _ = writer.send_with_version(
                                    PROTOCOL_VERSION,
                                    &reply,
                                    client_corr_id,
                                );
                            }
                            Ok(_) => {
                                send_error(
                                    writer,
                                    job_id,
                                    client_corr_id,
                                    -5,
                                    "unexpected warden reply after write commit",
                                );
                            }
                            Err((code, msg)) => {
                                send_error(writer, job_id, client_corr_id, code, msg);
                            }
                        }
                        return;
                    }
                    if let Err((code, msg)) = drain_warden_write_errors(
                        reader,
                        warden_stream,
                        first_chunk_corr,
                        corr,
                        check_placement,
                        control,
                    ) {
                        send_error(writer, job_id, client_corr_id, code, msg);
                        return;
                    }
                }
                _ => {
                    abort_warden(warden_stream, next_corr);
                    send_error(
                        writer,
                        job_id,
                        client_corr_id,
                        -22,
                        "unexpected message during filesystem write stream",
                    );
                    return;
                }
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn bridge_watch_stream<R: FsClientReader>(
    reader: &mut WardenFrameReader,
    warden_stream: &mut UnixStream,
    version: u16,
    watch_id: u64,
    client_corr_id: u64,
    writer: &FrameWriter,
    client_stream: &mut R,
    shutdown: &AtomicBool,
    check_placement: &(impl Fn() -> Result<(), (i32, String)> + Sync),
) {
    let closed = AtomicBool::new(false);
    let mut warden_close_half = warden_stream.try_clone().ok();

    thread::scope(|scope| {
        let closed_ref = &closed;
        scope.spawn(move || {
            while !closed_ref.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
                match read_client_frame_poll(client_stream) {
                    ClientRead::Timeout => continue,
                    ClientRead::Frame(msg)
                        if matches!(
                            *msg,
                            WorkerMessage::FsWatchClose { watch_id: wid } if wid == watch_id
                        ) =>
                    {
                        closed_ref.store(true, Ordering::Release);
                        break;
                    }
                    ClientRead::Eof | ClientRead::Error => {
                        closed_ref.store(true, Ordering::Release);
                        break;
                    }
                    ClientRead::Frame(_) => continue,
                }
            }
        });

        while !closed.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
            match reader.read_next(warden_stream) {
                Ok(FrameRead::Timeout) => {
                    if check_placement().is_err() {
                        closed.store(true, Ordering::Release);
                        break;
                    }
                }
                Ok(FrameRead::Eof) | Err(_) => {
                    closed.store(true, Ordering::Release);
                    break;
                }
                Ok(FrameRead::Frame(_, Msg::Exited(_))) => {
                    closed.store(true, Ordering::Release);
                    break;
                }
                Ok(FrameRead::Frame(_, Msg::FsWatchEvent(event))) if event.watch_id == watch_id => {
                    let msg = WorkerMessage::FsWatchEvent(event);
                    if writer
                        .send_with_version(PROTOCOL_VERSION, &msg, client_corr_id)
                        .is_err()
                    {
                        closed.store(true, Ordering::Release);
                        break;
                    }
                }
                Ok(FrameRead::Frame(_, _)) => continue,
            }
        }

        closed.store(true, Ordering::Release);
        if let Some(ref mut close_stream) = warden_close_half {
            let _ = write_warden_frame_with_version(
                close_stream,
                version,
                &Msg::FsWatchClose { watch_id },
                3,
            );
        }
    });
}

enum ClientRead {
    Frame(Box<WorkerMessage>),
    Timeout,
    Eof,
    Error,
}

/// Read one `WorkerMessage` frame from `client_stream`, returning [`ClientRead::Timeout`]
/// only when idle before the first byte of a frame so framing is never lost.
fn read_client_frame_poll<R: FsClientReader>(client_stream: &mut R) -> ClientRead {
    let _ = client_stream.set_read_timeout(Some(POLL_INTERVAL));
    let mut first = [0u8; 1];
    loop {
        match client_stream.read(&mut first) {
            Ok(0) => return ClientRead::Eof,
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return ClientRead::Timeout;
            }
            Err(_) => return ClientRead::Error,
        }
    }

    let _ = client_stream.set_read_timeout(Some(CONTROL_TIMEOUT));
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    hdr_buf[0] = first[0];
    if read_exact_retry(client_stream, &mut hdr_buf[1..]).is_err() {
        return ClientRead::Error;
    }
    let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
        return ClientRead::Error;
    };
    let payload_len = hdr.payload_len as usize;
    if payload_len > MAX_FRAME_PAYLOAD_LEN as usize {
        return ClientRead::Error;
    }

    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + payload_len);
    full.extend_from_slice(&hdr_buf);
    full.resize(FrameHeader::WIRE_LEN + payload_len, 0);
    if read_exact_retry(client_stream, &mut full[FrameHeader::WIRE_LEN..]).is_err() {
        return ClientRead::Error;
    }
    match WorkerMessage::decode_frame(&full) {
        Ok((_, msg)) => ClientRead::Frame(Box::new(msg)),
        Err(_) => ClientRead::Error,
    }
}

fn read_exact_retry<R: io::Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF reading client frame",
                ));
            }
            Ok(n) => {
                let tmp = buf;
                buf = &mut tmp[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
