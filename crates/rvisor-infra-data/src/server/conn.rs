use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustls::{ServerConfig, ServerConnection, StreamOwned};
use rvisor_infra_svid::{SvidRoleKind, peer_svid_from_server_conn};

use crate::auth::{Caller, GrantRule, JobGrant, grant_rule};
use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinReader, BinWriter, FLAG_CANCEL, FLAG_GRANT, FRAME_HEADER_LEN, FrameHeader, GRANT_HANDLE_LEN,
    MAX_DATA_FRAME_LEN, Opcode, RawFrameHeader, read_raw_frame, write_frame, write_raw_error_frame,
};
use crate::service::{BufferedBurstFrame, DataService};
use crate::tls::{
    BufferedConn, DEFAULT_TLS_HANDSHAKE_TIMEOUT, PendingWrite, complete_server_handshake,
    shutdown_server_tls,
};

use super::{DispatchFlag, InDispatch, MAX_GRANTS_PER_CONNECTION, TlsPeerIdentityConfig};

const IDLE_READ_TIMEOUT: Duration = Duration::from_millis(100);
/// A draining connection is closed once its client has sent nothing for this long.
const DRAIN_QUIET: Duration = Duration::from_millis(50);
/// A client that keeps sending to a draining connection is refused for at most this long.
const DRAIN_REFUSE_MAX: Duration = Duration::from_secs(1);
const ACTIVE_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const IO_BUF_CAPACITY: usize = 256 * 1024;
const MAX_RETAINED_REQ_BUF_CAP: usize = 1024 * 1024;
const MAX_DURABLE_BURST_FRAMES: usize = 64;
const MAX_DURABLE_BURST_BYTES: usize = 4 * 1024 * 1024;

pub(super) enum ConnStream {
    Tcp(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl ConnStream {
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::Tls(s) => s.sock.set_read_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            Self::Tls(s) => s.sock.set_write_timeout(dur),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }

    fn shutdown_tls(&mut self) {
        if let Self::Tls(s) = self {
            shutdown_server_tls(s);
        }
    }
}

impl PendingWrite for ConnStream {
    #[inline]
    fn wants_write(&self) -> bool {
        match self {
            Self::Tls(s) => s.conn.wants_write(),
            Self::Tcp(_) => false,
            #[cfg(unix)]
            Self::Unix(_) => false,
        }
    }
}

impl Read for ConnStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for ConnStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Tls(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

fn read_header_interruptible(
    conn: &mut BufferedConn<ConnStream>,
    stop: &AtomicBool,
) -> Result<Option<[u8; FRAME_HEADER_LEN]>, DataError> {
    let mut hdr = [0u8; FRAME_HEADER_LEN];
    let mut off = 0usize;
    let mut mid_frame_timeouts = 0u32;
    while off < FRAME_HEADER_LEN {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match conn.read(&mut hdr[off..]) {
            Ok(0) => {
                if off == 0 {
                    return Ok(None);
                }
                return Err(DataError::InvalidFrame(format!(
                    "unexpected EOF after {off} header bytes"
                )));
            }
            Ok(n) => {
                off += n;
                mid_frame_timeouts = 0;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof && off == 0 => return Ok(None),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if off == 0 {
                    continue;
                }
                mid_frame_timeouts += 1;
                if mid_frame_timeouts > 100 {
                    return Err(DataError::Timeout("timed out reading frame header".into()));
                }
            }
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(Some(hdr))
}

fn read_payload_interruptible(
    conn: &mut BufferedConn<ConnStream>,
    buf: &mut [u8],
    stop: &AtomicBool,
) -> Result<(), DataError> {
    let mut off = 0usize;
    let mut timeouts = 0u32;
    while off < buf.len() {
        if stop.load(Ordering::Relaxed) {
            return Err(DataError::Draining("server shutting down".into()));
        }
        match conn.read(&mut buf[off..]) {
            Ok(0) => {
                return Err(DataError::InvalidFrame(
                    "unexpected EOF reading frame payload".into(),
                ));
            }
            Ok(n) => {
                off += n;
                timeouts = 0;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                timeouts += 1;
                if timeouts > 100 {
                    return Err(DataError::Timeout("timed out reading frame payload".into()));
                }
            }
            Err(e) => return Err(DataError::Io(e.to_string())),
        }
    }
    Ok(())
}

/// Returns `true` ONLY when a COMPLETE next `RVDT` frame (24-byte header + full payload) is
/// already sitting in `conn.read_buffer()`, so reading the next frame cannot block on the socket!
#[inline]
fn has_complete_buffered_frame(buf: &[u8]) -> bool {
    if buf.len() < FRAME_HEADER_LEN {
        return false;
    }
    let payload_len = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]) as usize;
    if payload_len > MAX_DATA_FRAME_LEN as usize {
        return false;
    }
    buf.len() >= FRAME_HEADER_LEN.saturating_add(payload_len)
}

/// Pop a single COMPLETE eligible durable-burst frame ALREADY sitting inside `conn.read_buffer()`
/// without ever issuing a socket `read()` syscall (preserves B1 zero-stall guarantee!).
fn try_pop_buffered_durable_frame(
    conn: &mut BufferedConn<ConnStream>,
    service: &DataService,
    remaining_bytes: usize,
) -> Option<BufferedBurstFrame> {
    let buf = conn.read_buffer();
    if buf.len() < FRAME_HEADER_LEN {
        return None;
    }
    let hdr_arr: [u8; FRAME_HEADER_LEN] = buf[..FRAME_HEADER_LEN].try_into().ok()?;
    let raw = RawFrameHeader::decode(&hdr_arr);
    raw.check_framing().ok()?;
    let payload_len = raw.payload_len as usize;
    let total_len = FRAME_HEADER_LEN.checked_add(payload_len)?;
    if total_len > buf.len() || payload_len > remaining_bytes {
        return None;
    }
    let hdr = raw.validate(false).ok()?;
    let payload_slice = &buf[FRAME_HEADER_LEN..total_len];
    if !service.is_durable_burst_candidate(hdr.opcode, hdr.flags, payload_slice) {
        return None;
    }
    let payload = payload_slice.to_vec();
    conn.consume_read(total_len);
    Some(BufferedBurstFrame { hdr, payload })
}

/// Decide the connection-local slot before admission, which may commit a fence raise.
fn present_grant(
    service: &DataService,
    grants: &mut Vec<JobGrant>,
    bytes: &[u8],
    presenter: &str,
) -> Result<u32, DataError> {
    let grant = service.decode_grant(bytes, presenter)?;
    let slot = grants
        .iter()
        .position(|held| held.grant().job_id == grant.job_id)
        .unwrap_or(grants.len());
    if slot == MAX_GRANTS_PER_CONNECTION {
        return Err(DataError::InvalidArgument(format!(
            "this connection already holds {MAX_GRANTS_PER_CONNECTION} grants"
        )));
    }
    let admitted = service.admit_grant_with_raw(grant, Some(bytes))?;
    if slot == grants.len() {
        grants.push(admitted);
    } else {
        grants[slot] = admitted;
    }
    Ok(slot as u32)
}

/// Decode and admit a grant forwarded by an authenticated peer data node
/// (`Opcode::GrantPresentForwarded`).
fn present_forwarded_grant(
    service: &DataService,
    grants: &mut Vec<JobGrant>,
    payload: &[u8],
) -> Result<u32, DataError> {
    let mut r = BinReader::new(payload);
    let asserted_holder = r.read_str_slice()?;
    let grant_bytes = r.read_bytes_slice()?;
    r.finish()?;
    if asserted_holder.is_empty() {
        return Err(DataError::InvalidArgument(
            "forwarded grant requires a non-empty asserted holder".into(),
        ));
    }
    present_grant(service, grants, grant_bytes, asserted_holder)
}

/// Who a request frame acts for: the job whose grant handle ends its payload, or the peer.
/// Once the node checks grants, a `worker` peer may run without one only what touches no object.
fn frame_caller<'g>(
    service: &DataService,
    peer: Caller<'g>,
    grants: &'g [JobGrant],
    hdr: &FrameHeader,
    payload: &mut Vec<u8>,
) -> Result<Caller<'g>, DataError> {
    if (hdr.flags & FLAG_GRANT) != 0 {
        let Some(at) = payload.len().checked_sub(GRANT_HANDLE_LEN) else {
            return Err(DataError::InvalidFrame(
                "FLAG_GRANT on a payload shorter than a grant handle".into(),
            ));
        };
        let handle = u32::from_le_bytes(payload[at..].try_into().expect("four bytes"));
        payload.truncate(at);
        return grants
            .get(handle as usize)
            .map(Caller::Job)
            .ok_or_else(|| DataError::Unauthorized(format!("unknown grant handle {handle}")));
    }
    if service.grants_required()
        && peer == Caller::Role(SvidRoleKind::Worker)
        && grant_rule(hdr.opcode) != GrantRule::Free
    {
        return Err(DataError::Unauthorized(format!(
            "a worker needs a job's grant to run {:?}",
            hdr.opcode
        )));
    }
    Ok(peer)
}

pub(super) fn handle_connection(
    conn_id: u64,
    stream: ConnStream,
    tls_config: Option<Arc<ServerConfig>>,
    tls_peer_identity: Arc<TlsPeerIdentityConfig>,
    service: Arc<DataService>,
    stop: Arc<AtomicBool>,
    in_dispatch: Option<DispatchFlag>,
) {
    let (stream, caller, peer_uri) = if let Some(tls_cfg) = tls_config {
        let ConnStream::Tcp(tcp) = stream else {
            return;
        };
        let Ok(tls_stream) =
            complete_server_handshake(tls_cfg, tcp, DEFAULT_TLS_HANDSHAKE_TIMEOUT, &stop)
        else {
            return;
        };
        let Ok(peer_svid) = peer_svid_from_server_conn(&tls_stream.conn) else {
            return;
        };
        let Ok(caller) = Caller::from_verified_svid(
            &peer_svid,
            tls_peer_identity.trust_domain.as_deref(),
            tls_peer_identity.expected_shard.as_deref(),
        ) else {
            return;
        };
        (
            ConnStream::Tls(Box::new(tls_stream)),
            caller,
            peer_svid.to_spiffe_uri(),
        )
    } else {
        (stream, Caller::None, String::new())
    };

    let peer_frames = tls_peer_identity
        .operation_frames
        .as_deref()
        .filter(|_| caller == Caller::DataNode);
    let _ = stream.set_read_timeout(Some(IDLE_READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ACTIVE_WRITE_TIMEOUT));

    let mut conn = BufferedConn::new(stream, IO_BUF_CAPACITY, IO_BUF_CAPACITY);
    let mut req_payload = Vec::with_capacity(64 * 1024);
    let mut resp_writer = BinWriter::with_capacity(64 * 1024);
    let mut err_writer = BinWriter::with_capacity(512);
    let mut burst_frames: Vec<BufferedBurstFrame> = Vec::new();
    let mut burst_results: Vec<(FrameHeader, Result<Vec<u8>, DataError>)> = Vec::new();
    let mut grants: Vec<JobGrant> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        // NEVER block on socket reads while buffered responses (or TLS ciphertext) are waiting!
        if conn.has_pending_write()
            && !has_complete_buffered_frame(conn.read_buffer())
            && conn.flush().is_err()
        {
            break;
        }

        let hdr_bytes = match read_header_interruptible(&mut conn, &stop) {
            Ok(Some(b)) => b,
            Ok(None) => break,
            Err(err) => {
                let _ = write_raw_error_frame(&mut conn, 0, 0, &err, &mut err_writer);
                let _ = conn.flush();
                break;
            }
        };

        let raw = RawFrameHeader::decode(&hdr_bytes);
        if let Some(count) = peer_frames
            && raw.opcode != Opcode::Ping as u16
        {
            count.fetch_add(1, Ordering::Relaxed);
        }
        if let Err(err) = raw.check_framing() {
            // Magic mismatch or payload_len > 16 MiB: reject BEFORE allocating payload buffer!
            let _ =
                write_raw_error_frame(&mut conn, raw.opcode, raw.stream_id, &err, &mut err_writer);
            let _ = conn.flush();
            break;
        }

        let payload_len = raw.payload_len as usize;
        if payload_len > 0
            && conn.read_buffer().len() < payload_len
            && conn.has_pending_write()
            && conn.flush().is_err()
        {
            break;
        }
        req_payload.clear();
        req_payload.resize(payload_len, 0);
        if payload_len > 0
            && let Err(err) = read_payload_interruptible(&mut conn, &mut req_payload, &stop)
        {
            let _ =
                write_raw_error_frame(&mut conn, raw.opcode, raw.stream_id, &err, &mut err_writer);
            let _ = conn.flush();
            break;
        }

        let hdr = match raw.validate(false) {
            Ok(h) => h,
            Err(err) => {
                // Framing was valid so the stream stays aligned after returning InvalidFrame.
                if write_raw_error_frame(
                    &mut conn,
                    raw.opcode,
                    raw.stream_id,
                    &err,
                    &mut err_writer,
                )
                .is_err()
                {
                    break;
                }
                if !has_complete_buffered_frame(conn.read_buffer()) && conn.flush().is_err() {
                    break;
                }
                continue;
            }
        };

        // Flush any buffered pipelined responses (including TLS ciphertext) before parking on
        // a blocking or slow op (long-poll, FLAG_DURABLE, Lock/Future, durable_default, or
        // Global remote forward!).
        if conn.has_pending_write()
            && service.may_block_or_slow_op(hdr.opcode, hdr.flags, &req_payload)
            && conn.flush().is_err()
        {
            break;
        }

        if (hdr.flags & FLAG_CANCEL) != 0 && hdr.opcode != Opcode::CancelStream {
            let cancelled = if hdr.flags & FLAG_GRANT != 0 {
                frame_caller(&service, caller, &grants, &hdr, &mut req_payload).and_then(|job| {
                    service
                        .dispatch_frame_for_caller(
                            conn_id,
                            job,
                            Opcode::CancelStream,
                            hdr.flags,
                            hdr.stream_id,
                            hdr.stream_id.to_le_bytes().to_vec(),
                            &mut err_writer,
                        )
                        .0
                })
            } else {
                service.cancel_stream_for_conn(conn_id, hdr.stream_id);
                Ok(())
            };
            let err = cancelled.err().unwrap_or_else(|| {
                DataError::Cancelled(format!("stream {} cancelled", hdr.stream_id))
            });
            if write_raw_error_frame(
                &mut conn,
                hdr.opcode as u16,
                hdr.stream_id,
                &err,
                &mut err_writer,
            )
            .is_err()
            {
                break;
            }
            if !has_complete_buffered_frame(conn.read_buffer()) && conn.flush().is_err() {
                break;
            }
            continue;
        }

        if matches!(
            hdr.opcode,
            Opcode::GrantPresent | Opcode::GrantPresentForwarded
        ) {
            let presented = match hdr.opcode {
                Opcode::GrantPresent => {
                    if caller == Caller::Role(SvidRoleKind::Worker) {
                        present_grant(&service, &mut grants, &req_payload, &peer_uri)
                    } else {
                        Err(DataError::Unauthorized(
                            "only a worker presents a job's grant".into(),
                        ))
                    }
                }
                Opcode::GrantPresentForwarded => {
                    if caller == Caller::DataNode {
                        present_forwarded_grant(&service, &mut grants, &req_payload)
                    } else {
                        Err(DataError::Unauthorized(
                            "only a peer data node presents a forwarded grant".into(),
                        ))
                    }
                }
                _ => unreachable!(),
            };
            let written = match presented {
                Ok(handle) => {
                    let resp_hdr = FrameHeader::response(
                        hdr.opcode,
                        StatusCode::Ok,
                        hdr.stream_id,
                        GRANT_HANDLE_LEN as u32,
                    );
                    write_frame(&mut conn, &resp_hdr, &handle.to_le_bytes())
                }
                Err(err) => write_raw_error_frame(
                    &mut conn,
                    hdr.opcode as u16,
                    hdr.stream_id,
                    &err,
                    &mut err_writer,
                ),
            };
            if written.is_err()
                || (!has_complete_buffered_frame(conn.read_buffer()) && conn.flush().is_err())
            {
                break;
            }
            continue;
        }
        let caller = match frame_caller(&service, caller, &grants, &hdr, &mut req_payload) {
            Ok(caller) => caller,
            Err(err) => {
                if write_raw_error_frame(
                    &mut conn,
                    hdr.opcode as u16,
                    hdr.stream_id,
                    &err,
                    &mut err_writer,
                )
                .is_err()
                    || (!has_complete_buffered_frame(conn.read_buffer()) && conn.flush().is_err())
                {
                    break;
                }
                continue;
            }
        };

        // Pipelined durable-burst fast path: ONLY triggers when >= 2 complete eligible durable
        // frames are ALREADY sitting in `conn.read_buffer()` (zero latency overhead for `P=1` and
        // zero socket-read stalling per B1!). Uncontended pipelineable runs can share one `wait_synced`.
        if req_payload.len() <= MAX_DURABLE_BURST_BYTES
            && has_complete_buffered_frame(conn.read_buffer())
            && service.is_durable_burst_candidate(hdr.opcode, hdr.flags, &req_payload)
        {
            let rem_after_first = MAX_DURABLE_BURST_BYTES - req_payload.len();
            if let Some(second) =
                try_pop_buffered_durable_frame(&mut conn, &service, rem_after_first)
            {
                let mut burst_bytes = req_payload.len() + second.payload.len();
                burst_frames.clear();
                let first_payload = std::mem::take(&mut req_payload);
                burst_frames.push(BufferedBurstFrame {
                    hdr,
                    payload: first_payload,
                });
                burst_frames.push(second);
                while burst_frames.len() < MAX_DURABLE_BURST_FRAMES {
                    let rem = MAX_DURABLE_BURST_BYTES.saturating_sub(burst_bytes);
                    let Some(next_frame) = try_pop_buffered_durable_frame(&mut conn, &service, rem)
                    else {
                        break;
                    };
                    burst_bytes += next_frame.payload.len();
                    burst_frames.push(next_frame);
                }

                if let Some(count) = peer_frames {
                    count.fetch_add((burst_frames.len() - 1) as u64, Ordering::Relaxed);
                }
                let raised = in_dispatch
                    .as_deref()
                    .map(|f| InDispatch::raise(f, hdr.opcode));
                if raised.is_some() && service.is_shutdown() {
                    burst_results.clear();
                    burst_results.reserve(burst_frames.len());
                    for frame in burst_frames.drain(..) {
                        burst_results.push((frame.hdr, Err(draining())));
                    }
                } else {
                    service.dispatch_durable_burst(
                        conn_id,
                        caller,
                        &mut burst_frames,
                        &mut burst_results,
                    );
                }
                drop(raised);

                let mut write_failed = false;
                for (bhdr, bres) in burst_results.drain(..) {
                    let write_res = match bres {
                        Ok(payload) => {
                            if payload.len() > MAX_DATA_FRAME_LEN as usize {
                                let err = DataError::InvalidFrame(format!(
                                    "response payload length {} exceeds max {MAX_DATA_FRAME_LEN}",
                                    payload.len()
                                ));
                                write_raw_error_frame(
                                    &mut conn,
                                    bhdr.opcode as u16,
                                    bhdr.stream_id,
                                    &err,
                                    &mut err_writer,
                                )
                            } else {
                                let resp_hdr = FrameHeader::response(
                                    bhdr.opcode,
                                    StatusCode::Ok,
                                    bhdr.stream_id,
                                    payload.len() as u32,
                                );
                                write_frame(&mut conn, &resp_hdr, &payload)
                            }
                        }
                        Err(err) => write_raw_error_frame(
                            &mut conn,
                            bhdr.opcode as u16,
                            bhdr.stream_id,
                            &err,
                            &mut err_writer,
                        ),
                    };
                    if write_res.is_err() {
                        write_failed = true;
                        break;
                    }
                }
                if write_failed {
                    break;
                }
                if !has_complete_buffered_frame(conn.read_buffer()) && conn.flush().is_err() {
                    break;
                }
                continue;
            }
        }

        let is_fetch = hdr.opcode == Opcode::RingFetch;
        if is_fetch {
            crate::longpoll_probe::mark_fetch_enter();
        }
        let raised = in_dispatch
            .as_deref()
            .map(|f| InDispatch::raise(f, hdr.opcode));
        let (result, recycled_buf) = if raised.is_some() && service.is_shutdown() {
            (Err(draining()), req_payload)
        } else {
            service.dispatch_frame_for_caller(
                conn_id,
                caller,
                hdr.opcode,
                hdr.flags,
                hdr.stream_id,
                req_payload,
                &mut resp_writer,
            )
        };
        drop(raised);
        if is_fetch {
            crate::longpoll_probe::mark_fetch_encoded();
        }
        req_payload = if recycled_buf.capacity() > MAX_RETAINED_REQ_BUF_CAP {
            Vec::with_capacity(64 * 1024)
        } else {
            recycled_buf
        };

        let write_res = match result {
            Ok(()) => {
                let payload = resp_writer.as_slice();
                if payload.len() > MAX_DATA_FRAME_LEN as usize {
                    // Never drop the connection silently on response FrameTooLarge: return a clean
                    // InvalidFrame error response frame so stream framing stays intact!
                    let err = DataError::InvalidFrame(format!(
                        "response payload length {} exceeds max {MAX_DATA_FRAME_LEN}",
                        payload.len()
                    ));
                    write_raw_error_frame(
                        &mut conn,
                        hdr.opcode as u16,
                        hdr.stream_id,
                        &err,
                        &mut err_writer,
                    )
                } else {
                    let resp_hdr = FrameHeader::response(
                        hdr.opcode,
                        StatusCode::Ok,
                        hdr.stream_id,
                        payload.len() as u32,
                    );
                    write_frame(&mut conn, &resp_hdr, payload)
                }
            }
            Err(err) => write_raw_error_frame(
                &mut conn,
                hdr.opcode as u16,
                hdr.stream_id,
                &err,
                &mut err_writer,
            ),
        };
        if write_res.is_err() {
            break;
        }

        // Smart pipelined flush: ONLY skip flushing when a COMPLETE next frame is already
        // buffered in `conn.read_buffer()`!
        if !has_complete_buffered_frame(conn.read_buffer()) && conn.flush().is_err() {
            break;
        }
        if is_fetch {
            crate::longpoll_probe::mark_reply_dispatched();
        }
    }

    if stop.load(Ordering::Relaxed) {
        refuse_until_quiet(&mut conn, &mut err_writer);
    }
    let _ = conn.flush();
    conn.get_mut().shutdown_tls();
}

fn draining() -> DataError {
    DataError::Draining("server is shutting down".into())
}

/// The stream-0 `Draining` frame: every request executed on this connection has been answered
/// and none will run after it.
fn write_shutdown_notice<W: Write>(w: &mut W, scratch: &mut BinWriter) -> Result<(), DataError> {
    write_raw_error_frame(w, Opcode::Ping as u16, 0, &draining(), scratch)
}

/// Shutdown epilogue of a connection: the notice, then requests already on the wire are refused
/// one by one until the client hangs up or goes quiet.
fn refuse_until_quiet(conn: &mut BufferedConn<ConnStream>, scratch: &mut BinWriter) {
    if write_shutdown_notice(conn, scratch).is_err() || conn.flush().is_err() {
        return;
    }
    let err = draining();
    let _ = conn.get_ref().set_read_timeout(Some(DRAIN_QUIET));
    let give_up = Instant::now() + DRAIN_REFUSE_MAX;
    let mut payload = Vec::new();
    while Instant::now() < give_up {
        match read_raw_frame(conn, &mut payload) {
            Ok(Some(raw))
                if write_raw_error_frame(conn, raw.opcode, raw.stream_id, &err, scratch)
                    .is_ok()
                    && conn.flush().is_ok() => {}
            _ => break,
        }
    }
}
