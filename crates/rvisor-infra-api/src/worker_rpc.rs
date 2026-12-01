//! Direct worker TCP RPC (`RVSP` frames): `TerminateRequest`, `SnapshotRequest`, and the console
//! attach and read requests.
//!
//! On `POST /v1/sandboxes/<shard>:<sequence>/terminate`, `rvisor-infra-api`
//! resolves the job's current placement and worker endpoint from the request log
//! and delivers [`WorkerMessage::TerminateRequest`] directly to the worker's
//! `--listen` TCP address without hopping through the scheduler.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ring::hmac;
use rvisor_protocol::{
    AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, CONSOLE_PROTOCOL_VERSION,
    ConsoleAttachRequest, ConsoleReadRequest, ConsoleReadResponse, ConsoleStatus,
    DEFAULT_FRAME_VERSION, FrameHeader, JobId, MAX_FRAME_PAYLOAD_LEN, SnapshotRequest,
    SnapshotResponse, TerminateRequest, TerminateResponse, WorkerMessage,
};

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
) -> Result<TerminateResponse, WorkerRpcError> {
    let msg = if peer_key.is_some() {
        WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
            req,
            auth: [0; 32],
        })
    } else {
        WorkerMessage::TerminateRequest(req)
    };
    match call(listen_addr, msg, timeout, peer_key)?.1 {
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
) -> Result<SnapshotResponse, WorkerRpcError> {
    let msg = if peer_key.is_some() {
        WorkerMessage::AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest {
            req,
            auth: [0; 32],
        })
    } else {
        WorkerMessage::SnapshotRequest(req)
    };
    match call(listen_addr, msg, timeout, peer_key)?.1 {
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
        "unexpected worker reply to {what} for {}:{}: {reply:?}",
        job_id.shard, job_id.sequence
    ))
}

/// Ask the worker at `listen_addr` for a job's console stream. On
/// [`ConsoleStatus::Ok`] the returned connection carries console frames both ways.
pub(crate) fn open_console(
    listen_addr: &str,
    req: ConsoleAttachRequest,
    timeout: Duration,
    key: Option<&hmac::Key>,
) -> Result<(ConsoleStatus, TcpStream), WorkerRpcError> {
    match call_console(
        listen_addr,
        WorkerMessage::ConsoleAttachRequest(req),
        timeout,
        key,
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
) -> Result<ConsoleReadResponse, WorkerRpcError> {
    match call_console(
        listen_addr,
        WorkerMessage::ConsoleReadRequest(req),
        timeout,
        key,
    )?
    .1
    {
        WorkerMessage::ConsoleReadResponse(resp) if resp.job_id == req.job_id => Ok(resp),
        other => Err(WorkerRpcError::Protocol(format!(
            "unexpected worker reply to ConsoleReadRequest: {other:?}"
        ))),
    }
}

/// [`call`], tried a second time after a clean close without a reply, so that only a worker
/// that closes twice counts as not speaking the request.
fn call_console(
    listen_addr: &str,
    msg: WorkerMessage,
    timeout: Duration,
    key: Option<&hmac::Key>,
) -> Result<(TcpStream, WorkerMessage), WorkerRpcError> {
    match call(listen_addr, msg.clone(), timeout, key) {
        Err(WorkerRpcError::NoReply) => {
            std::thread::sleep(NO_REPLY_RETRY);
            call(listen_addr, msg, timeout, key)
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
    stop: &AtomicBool,
) -> Result<rvisor_protocol::WardenExecResult, WorkerRpcError> {
    let job_id = req.job_id;
    let (_, response) = call_with_read_timeout(
        addr,
        WorkerMessage::ExecRequest(req),
        connect_timeout,
        completion_timeout,
        key,
        Some(stop),
    )?;
    match response {
        WorkerMessage::ExecResponse(r) if r.job_id == job_id => Ok(r.result),
        _ => Err(WorkerRpcError::Protocol("unexpected exec response".into())),
    }
}

/// One request and its correlated reply on a fresh connection, which is returned too.
fn call(
    listen_addr: &str,
    msg: WorkerMessage,
    timeout: Duration,
    key: Option<&hmac::Key>,
) -> Result<(TcpStream, WorkerMessage), WorkerRpcError> {
    call_with_read_timeout(listen_addr, msg, timeout, timeout, key, None)
}

fn set_slice_timeout(
    stream: &TcpStream,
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
    stream.set_read_timeout(Some(slice))
}

fn call_with_read_timeout(
    listen_addr: &str,
    mut msg: WorkerMessage,
    timeout: Duration,
    read_timeout: Duration,
    key: Option<&hmac::Key>,
    stop: Option<&AtomicBool>,
) -> Result<(TcpStream, WorkerMessage), WorkerRpcError> {
    if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
        return Err(WorkerRpcError::Shutdown);
    }
    sign(&mut msg, key);
    static CORR_ID: AtomicU64 = AtomicU64::new(1);
    let correlation_id = CORR_ID.fetch_add(1, Ordering::Relaxed).max(1);

    let mut stream = connect_with_timeout(listen_addr, timeout)?;
    let _ = stream.set_nodelay(true);
    stream.set_write_timeout(Some(timeout))?;

    let version = match msg {
        WorkerMessage::ExecRequest(_) => rvisor_protocol::EXEC_PROTOCOL_VERSION,
        WorkerMessage::ConsoleAttachRequest(_) | WorkerMessage::ConsoleReadRequest(_) => {
            CONSOLE_PROTOCOL_VERSION
        }
        _ => DEFAULT_FRAME_VERSION,
    };
    let frame = msg
        .encode_frame_with_version(version, correlation_id)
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
        match stream.peek(&mut first) {
            Ok(0) => return Err(WorkerRpcError::NoReply),
            Ok(_) => break,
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
    let (hdr, reply) = read_worker_frame(&mut stream, deadline, stop)?;
    if hdr.correlation_id != correlation_id {
        return Err(WorkerRpcError::Protocol(format!(
            "correlation_id mismatch: expected {correlation_id}, got {}",
            hdr.correlation_id
        )));
    }
    Ok((stream, reply))
}

fn is_reset(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::ConnectionAborted
    )
}

fn connect_with_timeout(addr: &str, timeout: Duration) -> io::Result<TcpStream> {
    let mut last_err = None;
    for sa in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&sa, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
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
    stream: &mut TcpStream,
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> Result<(FrameHeader, WorkerMessage), WorkerRpcError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    read_exact_with_stop(stream, &mut hdr_buf, deadline, stop)?;
    let hdr = FrameHeader::decode_worker(&hdr_buf)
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
    stream: &mut TcpStream,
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
    Ok(())
}
