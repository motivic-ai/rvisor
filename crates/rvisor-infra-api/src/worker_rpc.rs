//! Direct worker TCP RPC (`RVSP` frames): `TerminateRequest`, `SnapshotRequest`, and the console
//! attach and read requests.
//!
//! On `POST /v1/sandboxes/<job_id>/terminate`, `rvisor-infra-api`
//! resolves the job's current placement and worker endpoint from the request log
//! and delivers [`WorkerMessage::TerminateRequest`] directly to the worker's
//! `--listen` TCP address without hopping through the scheduler.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ring::hmac;
use rvisor_infra_svid::{MtlsClientStream, MtlsTransportError};
use rvisor_protocol::{
    AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, ConsoleAttachRequest,
    ConsoleReadRequest, ConsoleReadResponse, ConsoleStatus, FrameHeader, JobId,
    MAX_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION, RuntimeExecStreamEvent, SnapshotRequest,
    SnapshotResponse, TerminateRequest, TerminateResponse, WorkerExecHandleRequest,
    WorkerExecHandleResult, WorkerMessage,
};

use crate::mtls::{ApiMtlsConnector, ApiMtlsError};

/// Transport stream to a worker's `--listen` port (plaintext TCP or SPIFFE mTLS 1.3).
#[derive(Debug)]
pub(crate) enum WorkerStream {
    Plain(TcpStream),
    Mtls(Box<MtlsClientStream>),
}

impl WorkerStream {
    pub(crate) fn tcp_ref(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Mtls(s) => s.get_ref(),
        }
    }
}

impl Read for WorkerStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Mtls(s) => s.read(buf),
        }
    }
}

impl Write for WorkerStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Mtls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Mtls(s) => s.flush(),
        }
    }
}

const INITIAL_FRAME_CAPACITY: usize = 256;
const READ_CHUNK_SIZE: usize = 4096;
const NO_REPLY_RETRY: Duration = Duration::from_millis(50);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Error returned while delivering a direct RPC frame to a worker.
#[derive(Debug)]
pub(crate) enum WorkerRpcError {
    Io(io::Error),
    Protocol(String),
    /// The worker closed the connection cleanly before any byte of a reply, on two tries in a
    /// row. A worker that predates the request's message tag does exactly this.
    NoReply,
    /// The worker reset the connection before any byte of a reply: it is busy (its inbound
    /// listener is full) or going away. Worth a retry.
    Refused,
    /// The API server's shutdown flag was set while waiting for a reply.
    Shutdown,
}

impl fmt::Display for WorkerRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "worker transport error: {err}"),
            Self::Protocol(msg) => write!(f, "worker protocol error: {msg}"),
            Self::NoReply => f.write_str("worker closed the connection without replying"),
            Self::Refused => f.write_str("worker reset the connection without replying"),
            Self::Shutdown => f.write_str("server shutting down"),
        }
    }
}

impl std::error::Error for WorkerRpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Protocol(_) | Self::NoReply | Self::Refused | Self::Shutdown => None,
        }
    }
}

impl From<io::Error> for WorkerRpcError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Deliver a single [`TerminateRequest`] over TCP (`RVSP` framing) to `listen_addr`
/// and read the correlated [`TerminateResponse`]. When `peer_key` is `Some`, wraps the
/// request in [`AuthenticatedTerminateRequest`] signed with HMAC-SHA256.
pub(crate) fn send_terminate_request(
    listen_addr: &str,
    req: TerminateRequest,
    timeout: Duration,
    peer_key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> Result<TerminateResponse, WorkerRpcError> {
    let msg = if peer_key.is_some() {
        WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
            req,
            auth: [0; 32],
        })
    } else {
        WorkerMessage::TerminateRequest(req)
    };
    match call(listen_addr, msg, timeout, peer_key, worker_mtls)?.1 {
        WorkerMessage::TerminateResponse(resp) if resp.job_id == req.job_id => Ok(resp),
        other => Err(unexpected_reply("TerminateRequest", req.job_id, &other)),
    }
}

/// Deliver a single [`SnapshotRequest`] to `listen_addr` and read the correlated
/// [`SnapshotResponse`]; the worker answers after the snapshot commits (and, for a stop,
/// after the sandbox exited), so `timeout` has to cover the whole snapshot. When
/// `peer_key` is `Some`, wraps the request in [`AuthenticatedSnapshotRequest`] signed
/// with HMAC-SHA256.
pub(crate) fn send_snapshot_request(
    listen_addr: &str,
    req: SnapshotRequest,
    timeout: Duration,
    peer_key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> Result<SnapshotResponse, WorkerRpcError> {
    let msg = if peer_key.is_some() {
        WorkerMessage::AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest {
            req,
            auth: [0; 32],
        })
    } else {
        WorkerMessage::SnapshotRequest(req)
    };
    match call(listen_addr, msg, timeout, peer_key, worker_mtls)?.1 {
        WorkerMessage::SnapshotResponse(resp)
            if resp.job_id == req.job_id && resp.epoch == req.epoch =>
        {
            Ok(resp)
        }
        other => Err(unexpected_reply("SnapshotRequest", req.job_id, &other)),
    }
}

fn unexpected_reply(what: &str, job_id: JobId, reply: &WorkerMessage) -> WorkerRpcError {
    WorkerRpcError::Protocol(format!(
        "unexpected worker reply to {what} for {}: {reply:?}",
        job_id
    ))
}

/// Ask the worker at `listen_addr` for a job's console stream. On
/// [`ConsoleStatus::Ok`] the returned connection carries console frames both ways.
pub(crate) fn open_console(
    listen_addr: &str,
    req: ConsoleAttachRequest,
    timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> Result<(ConsoleStatus, WorkerStream), WorkerRpcError> {
    match call_console(
        listen_addr,
        WorkerMessage::ConsoleAttachRequest(req),
        timeout,
        key,
        worker_mtls,
    )? {
        (stream, WorkerMessage::ConsoleAttachResponse(resp)) if resp.job_id == req.job_id => {
            Ok((resp.status, stream))
        }
        (_, other) => Err(WorkerRpcError::Protocol(format!(
            "unexpected worker reply to ConsoleAttachRequest: {other:?}"
        ))),
    }
}

/// Read output the worker at `listen_addr` holds for a job.
pub(crate) fn read_console(
    listen_addr: &str,
    req: ConsoleReadRequest,
    timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> Result<ConsoleReadResponse, WorkerRpcError> {
    match call_console(
        listen_addr,
        WorkerMessage::ConsoleReadRequest(req),
        timeout,
        key,
        worker_mtls,
    )?
    .1
    {
        WorkerMessage::ConsoleReadResponse(resp) if resp.job_id == req.job_id => Ok(resp),
        other => Err(WorkerRpcError::Protocol(format!(
            "unexpected worker reply to ConsoleReadRequest: {other:?}"
        ))),
    }
}

/// Read one sandbox attempt's bounded CPU/memory time series from the hosting worker (`#1543`).
pub(crate) fn read_job_series(
    listen_addr: &str,
    req: rvisor_protocol::WorkerJobSeriesRequest,
    timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> Result<rvisor_protocol::WorkerJobSeriesResponse, WorkerRpcError> {
    match call(
        listen_addr,
        WorkerMessage::JobSeriesRequest(req.clone()),
        timeout,
        key,
        worker_mtls,
    )?
    .1
    {
        WorkerMessage::JobSeriesResponse(resp)
            if resp.job_id == req.job_id && resp.attempt == req.attempt =>
        {
            Ok(resp)
        }
        other => Err(unexpected_reply("JobSeriesRequest", req.job_id, &other)),
    }
}

/// [`call`], tried a second time after a clean close without a reply, so that only a worker
/// that closes twice counts as not speaking the request.
fn call_console(
    listen_addr: &str,
    msg: WorkerMessage,
    timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> Result<(WorkerStream, WorkerMessage), WorkerRpcError> {
    match call(listen_addr, msg.clone(), timeout, key, worker_mtls) {
        Err(WorkerRpcError::NoReply) => {
            std::thread::sleep(NO_REPLY_RETRY);
            call(listen_addr, msg, timeout, key, worker_mtls)
        }
        other => other,
    }
}

/// Fill a request's peer MAC (`rvisor_protocol::peer_auth`) with `key`; without a key it
/// stays zeros.
fn sign(msg: &mut WorkerMessage, key: Option<&hmac::Key>) {
    if let Some(key) = key
        && let Some(input) = msg.peer_auth_input()
    {
        let tag = hmac::sign(key, &input);
        if let Ok(tag) = tag.as_ref().try_into() {
            msg.set_peer_auth(tag);
        }
    }
}

/// Exec is non-idempotent. Never replay it after a disconnect.
pub(crate) fn exec_on_worker(
    addr: &str,
    req: rvisor_protocol::WorkerExecRequest,
    connect_timeout: Duration,
    completion_timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
    stop: &AtomicBool,
) -> Result<rvisor_protocol::RuntimeExecResult, WorkerRpcError> {
    let job_id = req.job_id;
    let (_, response) = call_with_read_timeout(
        addr,
        WorkerMessage::ExecRequest(req),
        connect_timeout,
        completion_timeout,
        key,
        worker_mtls,
        Some(stop),
    )?;
    match response {
        WorkerMessage::ExecResponse(r) if r.job_id == job_id => Ok(r.result),
        _ => Err(WorkerRpcError::Protocol("unexpected exec response".into())),
    }
}

/// Deliver a unary [`WorkerExecHandleRequest`] (`Start`, `Poll`, `Output`, `Kill`) to a worker.
pub(crate) fn exec_handle_on_worker(
    addr: &str,
    req: WorkerExecHandleRequest,
    timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
    stop: &AtomicBool,
) -> Result<WorkerExecHandleResult, WorkerRpcError> {
    let job_id = req.job_id;
    let (_, response) = call_with_read_timeout(
        addr,
        WorkerMessage::ExecHandleRequest(req),
        timeout,
        timeout.saturating_add(Duration::from_secs(10)),
        key,
        worker_mtls,
        Some(stop),
    )?;
    match response {
        WorkerMessage::ExecHandleResponse(r) if r.job_id == job_id => Ok(r.result),
        _ => Err(WorkerRpcError::Protocol(
            "unexpected exec handle response".into(),
        )),
    }
}

/// Deliver a [`WorkerExecHandleRequest`] with `Subscribe` and return both the initial
/// response and the live [`WorkerStream`] carrying subsequent `ExecStreamEvent` frames.
pub(crate) fn open_exec_stream_on_worker(
    addr: &str,
    req: WorkerExecHandleRequest,
    timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
    stop: &AtomicBool,
) -> Result<(WorkerExecHandleResult, WorkerStream), WorkerRpcError> {
    let job_id = req.job_id;
    let (stream, response) = call_with_read_timeout(
        addr,
        WorkerMessage::ExecHandleRequest(req),
        timeout,
        timeout.saturating_add(Duration::from_secs(10)),
        key,
        worker_mtls,
        Some(stop),
    )?;
    match response {
        WorkerMessage::ExecHandleResponse(r) if r.job_id == job_id => Ok((r.result, stream)),
        _ => Err(WorkerRpcError::Protocol(
            "unexpected exec handle stream response".into(),
        )),
    }
}

/// Result of polling one frame from an open exec stream connection.
pub(crate) enum ExecStreamRead {
    Event(RuntimeExecStreamEvent),
    Timeout,
    Eof,
}

/// Read the next [`RuntimeExecStreamEvent`] from an open exec stream connection.
/// Returns [`ExecStreamRead::Timeout`] after one poll interval with no bytes so
/// callers can check for downstream client disconnect, and [`ExecStreamRead::Eof`]
/// on clean EOF or server shutdown.
pub(crate) fn read_exec_stream_event(
    stream: &mut WorkerStream,
    stop: &AtomicBool,
) -> Result<ExecStreamRead, WorkerRpcError> {
    stream
        .tcp_ref()
        .set_read_timeout(Some(SHUTDOWN_POLL_INTERVAL))?;
    let mut first = [0u8; 1];
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(ExecStreamRead::Eof);
        }
        match stream.read(&mut first) {
            Ok(0) => return Ok(ExecStreamRead::Eof),
            Ok(_) => break,
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof
                    && matches!(stream, WorkerStream::Mtls(_)) =>
            {
                return Ok(ExecStreamRead::Eof);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return Ok(ExecStreamRead::Timeout);
            }
            Err(e) if is_reset(&e) => return Ok(ExecStreamRead::Eof),
            Err(e) => return Err(WorkerRpcError::Io(e)),
        }
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let (_, msg) = read_worker_frame(stream, first[0], deadline, Some(stop))?;
    match msg {
        WorkerMessage::ExecStreamEvent(ev) => Ok(ExecStreamRead::Event(ev)),
        other => Err(WorkerRpcError::Protocol(format!(
            "unexpected exec stream frame: {other:?}"
        ))),
    }
}

/// Open a direct sandbox filesystem request on the worker at `listen_addr` and return
/// the established stream, request correlation id, and initial [`rvisor_protocol::WorkerFsOutcome`].
pub(crate) fn open_fs_request(
    listen_addr: &str,
    req: rvisor_protocol::WorkerFsRequest,
    connect_timeout: Duration,
    read_timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
    stop: &AtomicBool,
) -> Result<(WorkerStream, u64, rvisor_protocol::WorkerFsOutcome), WorkerRpcError> {
    let job_id = req.job_id;
    let (stream, corr_id, response) = call_with_read_timeout_and_corr(
        listen_addr,
        WorkerMessage::FsRequest(req),
        connect_timeout,
        read_timeout,
        key,
        worker_mtls,
        Some(stop),
    )?;
    match response {
        WorkerMessage::FsResponse(r) if r.job_id == job_id => Ok((stream, corr_id, r.outcome)),
        other => Err(unexpected_reply("FsRequest", job_id, &other)),
    }
}

/// Write a single framed [`WorkerMessage`] onto an established [`WorkerStream`].
pub(crate) fn write_worker_message(
    stream: &mut WorkerStream,
    msg: &WorkerMessage,
    correlation_id: u64,
    write_timeout: Duration,
) -> Result<(), WorkerRpcError> {
    stream.tcp_ref().set_write_timeout(Some(write_timeout))?;
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, correlation_id)
        .map_err(|e| WorkerRpcError::Protocol(format!("failed to encode worker message: {e}")))?;
    write_all_retry(stream, &frame).map_err(|err| {
        if is_reset(&err) {
            WorkerRpcError::Refused
        } else {
            WorkerRpcError::Io(err)
        }
    })
}

/// Outcome of polling for the next framed [`WorkerMessage`] on a streaming
/// [`WorkerStream`], distinguishing a clean pre-frame idle timeout (safe to
/// resume polling) from a mid-frame I/O timeout (which terminates the stream).
pub(crate) enum WorkerMessagePoll {
    Frame(FrameHeader, Box<WorkerMessage>),
    IdleTimeout,
    Eof,
}

/// Poll for the next framed [`WorkerMessage`] on an established [`WorkerStream`].
///
/// Waits up to `idle_timeout` before the first byte of a frame arrives, returning
/// [`WorkerMessagePoll::IdleTimeout`] only when zero bytes have been consumed so
/// callers can safely check for downstream client disconnect and continue. Once
/// byte 0 arrives, uses a fresh `frame_timeout` deadline for the remainder of the
/// frame so mid-frame timeouts return `Err(WorkerRpcError::Io(...))` instead of
/// desynchronizing RVSP framing.
pub(crate) fn poll_next_worker_message(
    stream: &mut WorkerStream,
    idle_timeout: Duration,
    frame_timeout: Duration,
    stop: &AtomicBool,
) -> Result<WorkerMessagePoll, WorkerRpcError> {
    let idle_deadline = Instant::now() + idle_timeout;
    set_slice_timeout(stream, idle_deadline, Some(stop))?;
    let mut first = [0u8; 1];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(WorkerRpcError::Shutdown);
        }
        match stream.read(&mut first) {
            Ok(0) => return Ok(WorkerMessagePoll::Eof),
            Ok(_) => break,
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof
                    && matches!(stream, WorkerStream::Mtls(_)) =>
            {
                return Ok(WorkerMessagePoll::Eof);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if stop.load(Ordering::Relaxed) {
                    return Err(WorkerRpcError::Shutdown);
                }
                if Instant::now() >= idle_deadline {
                    return Ok(WorkerMessagePoll::IdleTimeout);
                }
                set_slice_timeout(stream, idle_deadline, Some(stop))?;
            }
            Err(e) if is_reset(&e) => return Err(WorkerRpcError::Refused),
            Err(e) => return Err(WorkerRpcError::Io(e)),
        }
    }
    let frame_deadline = Instant::now() + frame_timeout;
    let (hdr, msg) = read_worker_frame(stream, first[0], frame_deadline, Some(stop))?;
    Ok(WorkerMessagePoll::Frame(hdr, Box::new(msg)))
}

/// Read the next framed [`WorkerMessage`] from an established [`WorkerStream`].
/// Returns `Ok(None)` on clean EOF.
pub(crate) fn read_next_worker_message(
    stream: &mut WorkerStream,
    read_timeout: Duration,
    stop: &AtomicBool,
) -> Result<Option<(FrameHeader, WorkerMessage)>, WorkerRpcError> {
    match poll_next_worker_message(stream, read_timeout, read_timeout, stop)? {
        WorkerMessagePoll::Frame(hdr, msg) => Ok(Some((hdr, *msg))),
        WorkerMessagePoll::Eof => Ok(None),
        WorkerMessagePoll::IdleTimeout => Err(WorkerRpcError::Io(io::Error::new(
            ErrorKind::TimedOut,
            "timed out waiting for worker message",
        ))),
    }
}

/// One request and its correlated reply on a fresh connection, which is returned too.
fn call(
    listen_addr: &str,
    msg: WorkerMessage,
    timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> Result<(WorkerStream, WorkerMessage), WorkerRpcError> {
    call_with_read_timeout(listen_addr, msg, timeout, timeout, key, worker_mtls, None)
}

fn set_slice_timeout(
    stream: &WorkerStream,
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> io::Result<()> {
    let rem = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let slice = if stop.is_some() {
        rem.min(SHUTDOWN_POLL_INTERVAL)
    } else {
        rem
    };
    stream.tcp_ref().set_read_timeout(Some(slice))
}

fn call_with_read_timeout(
    listen_addr: &str,
    msg: WorkerMessage,
    timeout: Duration,
    read_timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
    stop: Option<&AtomicBool>,
) -> Result<(WorkerStream, WorkerMessage), WorkerRpcError> {
    let (stream, _, reply) = call_with_read_timeout_and_corr(
        listen_addr,
        msg,
        timeout,
        read_timeout,
        key,
        worker_mtls,
        stop,
    )?;
    Ok((stream, reply))
}

fn call_with_read_timeout_and_corr(
    listen_addr: &str,
    mut msg: WorkerMessage,
    timeout: Duration,
    read_timeout: Duration,
    key: Option<&hmac::Key>,
    worker_mtls: Option<&ApiMtlsConnector>,
    stop: Option<&AtomicBool>,
) -> Result<(WorkerStream, u64, WorkerMessage), WorkerRpcError> {
    if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
        return Err(WorkerRpcError::Shutdown);
    }
    sign(&mut msg, key);
    static CORR_ID: AtomicU64 = AtomicU64::new(1);
    let correlation_id = CORR_ID.fetch_add(1, Ordering::Relaxed).max(1);

    let mut stream = connect_worker_stream(listen_addr, timeout, worker_mtls)?;
    let _ = stream.tcp_ref().set_nodelay(true);
    stream.tcp_ref().set_write_timeout(Some(timeout))?;

    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, correlation_id)
        .map_err(|e| WorkerRpcError::Protocol(format!("failed to encode worker request: {e}")))?;
    if let Err(err) = write_all_retry(&mut stream, &frame) {
        return Err(if is_reset(&err) {
            WorkerRpcError::Refused
        } else {
            WorkerRpcError::Io(err)
        });
    }

    let deadline = Instant::now() + read_timeout;
    set_slice_timeout(&stream, deadline, stop)?;
    let mut first = [0u8; 1];
    loop {
        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            return Err(WorkerRpcError::Shutdown);
        }
        match stream.read(&mut first) {
            Ok(0) => return Err(WorkerRpcError::NoReply),
            Ok(_) => break,
            Err(e)
                if e.kind() == ErrorKind::UnexpectedEof
                    && matches!(stream, WorkerStream::Mtls(_)) =>
            {
                return Err(WorkerRpcError::NoReply);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                    return Err(WorkerRpcError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(WorkerRpcError::Io(e));
                }
                set_slice_timeout(&stream, deadline, stop)?;
            }
            Err(e) if is_reset(&e) => return Err(WorkerRpcError::Refused),
            Err(e) => return Err(WorkerRpcError::Io(e)),
        }
    }
    let (hdr, reply) = read_worker_frame(&mut stream, first[0], deadline, stop)?;
    if hdr.correlation_id != correlation_id {
        return Err(WorkerRpcError::Protocol(format!(
            "correlation_id mismatch: expected {correlation_id}, got {}",
            hdr.correlation_id
        )));
    }
    Ok((stream, correlation_id, reply))
}

fn is_reset(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::ConnectionAborted
    )
}

fn mtls_err_to_io(err: ApiMtlsError) -> io::Error {
    match err {
        ApiMtlsError::Io(io_err) => io_err,
        ApiMtlsError::Transport(MtlsTransportError::Io(io_err)) => io_err,
        other => io::Error::other(other.to_string()),
    }
}

fn connect_worker_stream(
    addr: &str,
    timeout: Duration,
    worker_mtls: Option<&ApiMtlsConnector>,
) -> io::Result<WorkerStream> {
    let mut last_err = None;
    for sa in addr.to_socket_addrs()? {
        match worker_mtls {
            Some(connector) => match connector.connect_worker(sa, connector.trust_domain()) {
                Ok((stream, _peer)) => return Ok(WorkerStream::Mtls(Box::new(stream))),
                Err(err) => last_err = Some(mtls_err_to_io(err)),
            },
            None => match TcpStream::connect_timeout(&sa, timeout) {
                Ok(stream) => return Ok(WorkerStream::Plain(stream)),
                Err(err) => last_err = Some(err),
            },
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("could not resolve worker address `{addr}`"),
        )
    }))
}

fn read_worker_frame(
    stream: &mut WorkerStream,
    first_byte: u8,
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> Result<(FrameHeader, WorkerMessage), WorkerRpcError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    hdr_buf[0] = first_byte;
    read_exact_with_stop(stream, &mut hdr_buf[1..], deadline, stop)?;
    let hdr = FrameHeader::decode(&hdr_buf)
        .map_err(|e| WorkerRpcError::Protocol(format!("invalid worker frame header: {e}")))?;
    let payload_len = hdr.payload_len as usize;
    if payload_len > MAX_FRAME_PAYLOAD_LEN as usize {
        return Err(WorkerRpcError::Protocol(format!(
            "worker frame payload too large: {payload_len} > {MAX_FRAME_PAYLOAD_LEN}"
        )));
    }

    let mut full =
        Vec::with_capacity(FrameHeader::WIRE_LEN + payload_len.min(INITIAL_FRAME_CAPACITY));
    full.extend_from_slice(&hdr_buf);

    let mut remaining = payload_len;
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    while remaining > 0 {
        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            return Err(WorkerRpcError::Shutdown);
        }
        let to_read = remaining.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => {
                return Err(WorkerRpcError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF reading worker frame payload",
                )));
            }
            Ok(n) => {
                full.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                    return Err(WorkerRpcError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(WorkerRpcError::Io(e));
                }
                set_slice_timeout(stream, deadline, stop)?;
            }
            Err(e) => return Err(WorkerRpcError::Io(e)),
        }
    }

    WorkerMessage::decode_frame(&full)
        .map_err(|e| WorkerRpcError::Protocol(format!("failed to decode worker frame: {e}")))
}

fn read_exact_with_stop(
    stream: &mut WorkerStream,
    mut buf: &mut [u8],
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> Result<(), WorkerRpcError> {
    while !buf.is_empty() {
        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            return Err(WorkerRpcError::Shutdown);
        }
        match stream.read(buf) {
            Ok(0) => {
                return Err(WorkerRpcError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF reading worker frame header",
                )));
            }
            Ok(n) => {
                let tmp = buf;
                buf = &mut tmp[n..];
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                    return Err(WorkerRpcError::Shutdown);
                }
                if Instant::now() >= deadline {
                    return Err(WorkerRpcError::Io(e));
                }
                set_slice_timeout(stream, deadline, stop)?;
            }
            Err(e) => return Err(WorkerRpcError::Io(e)),
        }
    }
    Ok(())
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write complete worker frame",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}
