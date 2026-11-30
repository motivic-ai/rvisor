//! Direct worker TCP RPC (`RVSP` frames) for `TerminateRequest` and `SnapshotRequest` delivery.
//!
//! On `POST /v1/sandboxes/<shard>:<sequence>/terminate`, `rvisor-infra-api`
//! resolves the job's current placement and worker endpoint from the request log
//! and delivers [`WorkerMessage::TerminateRequest`] directly to the worker's
//! `--listen` TCP address without hopping through the scheduler.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_protocol::{
    FrameHeader, JobId, MAX_FRAME_PAYLOAD_LEN, SnapshotRequest, SnapshotResponse, TerminateRequest,
    TerminateResponse, WorkerMessage,
};

const INITIAL_FRAME_CAPACITY: usize = 256;
const READ_CHUNK_SIZE: usize = 4096;

/// Error returned while delivering a direct RPC frame to a worker.
#[derive(Debug)]
pub(crate) enum WorkerRpcError {
    Io(io::Error),
    Protocol(String),
}

impl fmt::Display for WorkerRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "worker transport error: {err}"),
            Self::Protocol(msg) => write!(f, "worker protocol error: {msg}"),
        }
    }
}

impl std::error::Error for WorkerRpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Protocol(_) => None,
        }
    }
}

impl From<io::Error> for WorkerRpcError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Deliver a single [`TerminateRequest`] over TCP (`RVSP` framing) to `listen_addr`
/// and read the correlated [`TerminateResponse`].
pub(crate) fn send_terminate_request(
    listen_addr: &str,
    req: TerminateRequest,
    timeout: Duration,
) -> Result<TerminateResponse, WorkerRpcError> {
    match round_trip(listen_addr, WorkerMessage::TerminateRequest(req), timeout)? {
        WorkerMessage::TerminateResponse(resp) if resp.job_id == req.job_id => Ok(resp),
        other => Err(unexpected_reply("TerminateRequest", req.job_id, &other)),
    }
}

/// Deliver a single [`SnapshotRequest`] to `listen_addr` and read the correlated
/// [`SnapshotResponse`]; the worker answers after the snapshot commits (and, for a stop,
/// after the sandbox exited), so `timeout` has to cover the whole snapshot.
pub(crate) fn send_snapshot_request(
    listen_addr: &str,
    req: SnapshotRequest,
    timeout: Duration,
) -> Result<SnapshotResponse, WorkerRpcError> {
    match round_trip(listen_addr, WorkerMessage::SnapshotRequest(req), timeout)? {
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

fn round_trip(
    listen_addr: &str,
    msg: WorkerMessage,
    timeout: Duration,
) -> Result<WorkerMessage, WorkerRpcError> {
    static CORR_ID: AtomicU64 = AtomicU64::new(1);
    let correlation_id = CORR_ID.fetch_add(1, Ordering::Relaxed).max(1);

    let mut stream = connect_with_timeout(listen_addr, timeout)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let frame = msg
        .encode_frame(correlation_id)
        .map_err(|e| WorkerRpcError::Protocol(format!("failed to encode {msg:?}: {e}")))?;
    write_all_retry(&mut stream, &frame)?;

    let (hdr, reply) = read_worker_frame(&mut stream)?;
    if hdr.correlation_id != correlation_id {
        return Err(WorkerRpcError::Protocol(format!(
            "correlation_id mismatch: expected {correlation_id}, got {}",
            hdr.correlation_id
        )));
    }
    Ok(reply)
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

fn read_worker_frame<R: Read>(
    reader: &mut R,
) -> Result<(FrameHeader, WorkerMessage), WorkerRpcError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    read_exact_retry(reader, &mut hdr_buf)?;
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
        let to_read = remaining.min(chunk.len());
        match reader.read(&mut chunk[..to_read]) {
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
            Err(e) => return Err(WorkerRpcError::Io(e)),
        }
    }

    WorkerMessage::decode_frame(&full)
        .map_err(|e| WorkerRpcError::Protocol(format!("failed to decode worker frame: {e}")))
}

fn read_exact_retry<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF reading worker frame header",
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
