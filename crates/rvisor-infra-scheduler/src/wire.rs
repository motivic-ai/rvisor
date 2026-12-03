//! Bounded framed binary I/O helpers and non-blocking per-worker outbound writer
//! for `rvisor_protocol::WorkerMessage`.
//!
//! - Enforces strict handshake and cumulative per-frame deadlines so silent or
//!   slowloris peers cannot pin handler threads or stall shutdown.
//! - Reads frame payloads incrementally in fixed chunks capped at
//!   [`rvisor_protocol::MAX_FRAME_PAYLOAD_LEN`] without eager multi-megabyte allocations.
//! - Shuts down the underlying TCP stream on any write error so partial frames
//!   never corrupt subsequent wire framing.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::diagnostics::Diagnostics;
use rvisor_infra_svid::MtlsServerStream;
use rvisor_protocol::{
    DEFAULT_FRAME_VERSION, FRAME_MAGIC, FrameHeader, MAX_FRAME_PAYLOAD_LEN, WorkerMessage,
};

/// Maximum permitted payload length on a wire frame (16 MiB).
pub const MAX_FRAME_PAYLOAD: usize = MAX_FRAME_PAYLOAD_LEN as usize;

/// Cap for initial frame buffer pre-allocation before payload bytes arrive.
const INITIAL_FRAME_CAPACITY: usize = 4096;

/// Bounded chunk size used when reading frame payloads incrementally.
const READ_CHUNK_SIZE: usize = 8192;

/// Short poll timeout while waiting for frame bytes so shutdown and deadlines fire promptly.
pub const IDLE_READ_POLL: Duration = Duration::from_millis(50);

/// Maximum wall-clock duration allowed for an accepted connection to complete its
/// leading protocol magic and initial `JoinRequest` handshake.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum cumulative wall-clock duration allowed to receive a complete frame once
/// its leading bytes have started arriving, and write timeout for outbound frames.
pub const ACTIVE_FRAME_DEADLINE: Duration = Duration::from_secs(10);

/// A frame whose write takes this long is logged: a lease renewal's reply can be queued behind it.
const SLOW_FRAME_WRITE: Duration = Duration::from_secs(1);

/// Maximum number of queued outbound frames per worker before disconnecting the stalled peer.
pub const MAX_OUTBOUND_FRAMES: usize = 256;

const MAX_RUN_BYTES: usize = 64 * 1024;

/// Transport stream for an accepted scheduler connection (plaintext TCP or mTLS 1.3).
pub enum WorkerIo {
    Plain(TcpStream),
    Mtls(Box<MtlsServerStream>),
}

impl WorkerIo {
    /// Returns a reference to the underlying [`TcpStream`].
    pub fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Mtls(s) => s.get_ref(),
        }
    }

    /// Splits this connection into an independent reader half and outbound writer half.
    ///
    /// Plaintext TCP clones the socket directly (zero overhead). mTLS shares the
    /// `MtlsServerStream` behind a mutex for frame I/O while keeping a separate `TcpStream`
    /// clone for lock-free `peek` readiness waits and non-blocking `shutdown`.
    pub fn into_split(self) -> io::Result<(WorkerReadHalf, WorkerWriteHalf)> {
        match self {
            Self::Plain(tcp) => {
                let write_half = tcp.try_clone()?;
                Ok((
                    WorkerReadHalf::Plain(tcp),
                    WorkerWriteHalf::Plain(write_half),
                ))
            }
            Self::Mtls(mtls) => {
                let peek_sock = mtls.get_ref().try_clone()?;
                let shutdown_sock = mtls.get_ref().try_clone()?;
                let shared = Arc::new(Mutex::new(mtls));
                Ok((
                    WorkerReadHalf::Mtls {
                        stream: Arc::clone(&shared),
                        peek_sock,
                    },
                    WorkerWriteHalf::Mtls {
                        stream: shared,
                        shutdown_sock,
                    },
                ))
            }
        }
    }
}

impl Read for WorkerIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Mtls(s) => s.read(buf),
        }
    }
}

impl Write for WorkerIo {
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

/// Reader half of an established worker connection (plaintext TCP or mTLS 1.3).
pub enum WorkerReadHalf {
    Plain(TcpStream),
    Mtls {
        stream: Arc<Mutex<Box<MtlsServerStream>>>,
        peek_sock: TcpStream,
    },
}

/// Writer half of an established worker connection (plaintext TCP or mTLS 1.3).
pub enum WorkerWriteHalf {
    Plain(TcpStream),
    Mtls {
        stream: Arc<Mutex<Box<MtlsServerStream>>>,
        shutdown_sock: TcpStream,
    },
}

impl WorkerWriteHalf {
    fn try_clone_shutdown_socket(&self) -> io::Result<TcpStream> {
        match self {
            Self::Plain(s) => s.try_clone(),
            Self::Mtls { shutdown_sock, .. } => shutdown_sock.try_clone(),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_write_timeout(timeout),
            Self::Mtls { shutdown_sock, .. } => shutdown_sock.set_write_timeout(timeout),
        }
    }

    fn peer_addr(&self) -> io::Result<SocketAddr> {
        match self {
            Self::Plain(s) => s.peer_addr(),
            Self::Mtls { shutdown_sock, .. } => shutdown_sock.peer_addr(),
        }
    }

    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(s) => write_all_retry(s, frame),
            Self::Mtls { stream, .. } => {
                let mut guard = stream.lock().unwrap_or_else(|e| e.into_inner());
                write_all_retry(&mut **guard, frame)?;
                guard.flush()
            }
        }
    }
}

/// Stream supporting bounded-poll reads for framed worker I/O.
pub trait PollReadStream {
    fn poll_read(&mut self, buf: &mut [u8], poll: Duration) -> io::Result<usize>;
}

impl PollReadStream for TcpStream {
    fn poll_read(&mut self, buf: &mut [u8], poll: Duration) -> io::Result<usize> {
        let _ = self.set_read_timeout(Some(poll.max(Duration::from_millis(1))));
        self.read(buf)
    }
}

impl PollReadStream for WorkerIo {
    fn poll_read(&mut self, buf: &mut [u8], poll: Duration) -> io::Result<usize> {
        let _ = self
            .tcp_stream()
            .set_read_timeout(Some(poll.max(Duration::from_millis(1))));
        self.read(buf)
    }
}

impl PollReadStream for WorkerReadHalf {
    fn poll_read(&mut self, buf: &mut [u8], poll: Duration) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.poll_read(buf, poll),
            Self::Mtls { stream, peek_sock } => {
                // First try a non-blocking read under the mutex so already-decrypted
                // TLS records or ready ciphertext are consumed immediately without
                // holding the mutex across an idle wait.
                let first = {
                    let mut guard = stream.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = guard.get_ref().set_nonblocking(true);
                    let res = guard.read(buf);
                    let _ = guard.get_ref().set_nonblocking(false);
                    res
                };
                match first {
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => {}
                    other => return other,
                }

                // Wait for ciphertext (or EOF) on the cloned socket without holding the
                // TLS mutex so outbound writes proceed with zero contention.
                let _ = peek_sock.set_read_timeout(Some(poll.max(Duration::from_millis(1))));
                let mut peek_byte = [0u8; 1];
                match peek_sock.peek(&mut peek_byte) {
                    Ok(_) => {
                        let mut guard = stream.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = guard.get_ref().set_nonblocking(true);
                        let res = guard.read(buf);
                        let _ = guard.get_ref().set_nonblocking(false);
                        res
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) =>
                    {
                        Err(io::Error::new(ErrorKind::WouldBlock, "mTLS poll timeout"))
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }
}

/// Stream supporting synchronous bounded writes (used for 1-RTT `JoinResponse`).
pub trait SyncWriteStream: Write {
    fn tcp_socket(&self) -> &TcpStream;
}

impl SyncWriteStream for TcpStream {
    fn tcp_socket(&self) -> &TcpStream {
        self
    }
}

impl SyncWriteStream for WorkerIo {
    fn tcp_socket(&self) -> &TcpStream {
        self.tcp_stream()
    }
}

struct OutboundQueue {
    frames: VecDeque<Vec<u8>>,
    closed: bool,
    // The tail was appended by enqueue_all.
    open_run: bool,
}

/// Non-blocking bounded outbound frame queue backed by a dedicated writer thread.
///
/// Enqueueing never blocks on socket I/O, so one stalled worker cannot stall the
/// shared placement loop. Queue overflow or any write error immediately closes
/// both halves of the TCP stream so partial bytes never corrupt framing.
pub struct WorkerOutbound {
    stream: TcpStream,
    protocol_version: u16,
    queue: Mutex<OutboundQueue>,
    cv: Condvar,
}

impl WorkerOutbound {
    /// Spawn a dedicated outbound writer thread for `stream` using `protocol_version`.
    ///
    /// Caller MUST call [`Self::shutdown`] and join the returned [`JoinHandle`] when
    /// the worker session ends so no writer threads ever leak.
    pub fn spawn(
        stream: TcpStream,
        protocol_version: u16,
    ) -> io::Result<(Arc<Self>, JoinHandle<()>)> {
        Self::spawn_with_diagnostics(stream, protocol_version, None)
    }

    pub(crate) fn spawn_with_diagnostics(
        stream: TcpStream,
        protocol_version: u16,
        diagnostics: Option<Diagnostics>,
    ) -> io::Result<(Arc<Self>, JoinHandle<()>)> {
        Self::spawn_io_with_diagnostics(
            WorkerWriteHalf::Plain(stream),
            protocol_version,
            diagnostics,
        )
    }

    pub(crate) fn spawn_io_with_diagnostics(
        write_half: WorkerWriteHalf,
        protocol_version: u16,
        diagnostics: Option<Diagnostics>,
    ) -> io::Result<(Arc<Self>, JoinHandle<()>)> {
        let _ = write_half.set_write_timeout(Some(ACTIVE_FRAME_DEADLINE));
        let shutdown_stream = write_half.try_clone_shutdown_socket()?;
        let outbound = Arc::new(Self::new(shutdown_stream, protocol_version));
        let thread_outbound = Arc::clone(&outbound);
        let handle = thread::Builder::new()
            .name("rvisor-sched-writer".into())
            .spawn(move || run_outbound_writer(write_half, thread_outbound, diagnostics))?;
        Ok((outbound, handle))
    }

    fn new(stream: TcpStream, protocol_version: u16) -> Self {
        Self {
            stream,
            protocol_version,
            queue: Mutex::new(OutboundQueue {
                frames: VecDeque::new(),
                closed: false,
                open_run: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Return the negotiated protocol version used by this outbound channel.
    pub fn protocol_version(&self) -> u16 {
        self.protocol_version
    }

    /// Shut down both halves of the underlying socket and wake the writer thread.
    pub fn shutdown(&self) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            q.frames.clear();
        }
        let _ = self.stream.shutdown(Shutdown::Both);
        self.cv.notify_all();
    }

    /// Encode `msg` and enqueue it without blocking on socket I/O.
    ///
    /// If the outbound queue is closed or full (`>= MAX_OUTBOUND_FRAMES`), shuts
    /// down the connection immediately and returns an I/O error.
    pub fn enqueue(&self, msg: &WorkerMessage, correlation_id: u64) -> io::Result<()> {
        self.push(msg, correlation_id, false)
    }

    /// [`Self::enqueue`] ahead of every frame still queued, for replies that must not wait
    /// behind spawn batches.
    pub fn enqueue_urgent(&self, msg: &WorkerMessage, correlation_id: u64) -> io::Result<()> {
        self.push(msg, correlation_id, true)
    }

    /// [`Self::enqueue`] for several frames as one entry of the queue, written back to back. A
    /// call joins a queued tail run while its existing length is below 64 KiB.
    pub fn enqueue_all(&self, frames: &[(WorkerMessage, u64)]) -> io::Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::new();
        for (msg, correlation_id) in frames {
            bytes.extend(self.encode(msg, *correlation_id)?);
        }
        self.push_bytes(bytes, false, true)
    }

    /// Queues bytes that are not a frame: a test's way to keep the writer in one write.
    #[cfg(test)]
    pub(crate) fn enqueue_raw(&self, bytes: Vec<u8>) {
        self.push_bytes(bytes, false, false).unwrap();
    }

    fn encode(&self, msg: &WorkerMessage, correlation_id: u64) -> io::Result<Vec<u8>> {
        msg.encode_frame_with_version(self.protocol_version, correlation_id)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))
    }

    fn push(&self, msg: &WorkerMessage, correlation_id: u64, front: bool) -> io::Result<()> {
        self.push_bytes(self.encode(msg, correlation_id)?, front, false)
    }

    fn push_bytes(&self, bytes: Vec<u8>, front: bool, run: bool) -> io::Result<()> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "worker outbound queue is closed",
            ));
        }
        if run
            && q.open_run
            && let Some(last) = q.frames.back_mut()
            && last.len() < MAX_RUN_BYTES
        {
            last.extend(bytes);
            return Ok(());
        }
        if q.frames.len() >= MAX_OUTBOUND_FRAMES {
            q.closed = true;
            q.frames.clear();
            drop(q);
            let _ = self.stream.shutdown(Shutdown::Both);
            self.cv.notify_all();
            return Err(io::Error::new(
                ErrorKind::WouldBlock,
                "worker outbound queue overflow; closing stalled worker",
            ));
        }
        if front {
            q.frames.push_front(bytes);
        } else {
            q.frames.push_back(bytes);
            q.open_run = run;
        }
        drop(q);
        self.cv.notify_one();
        Ok(())
    }
}

fn run_outbound_writer(
    mut stream: WorkerWriteHalf,
    outbound: Arc<WorkerOutbound>,
    diagnostics: Option<Diagnostics>,
) {
    let peer = stream.peer_addr().ok();
    loop {
        let frame = {
            let mut q = outbound.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(frame) = q.frames.pop_front() {
                    q.open_run &= !q.frames.is_empty();
                    break frame;
                }
                if q.closed {
                    return;
                }
                q = outbound.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };

        let started = Instant::now();
        let written = stream.write_frame(&frame);
        let took = started.elapsed();
        if written.is_err() {
            outbound.shutdown();
        }
        if took >= SLOW_FRAME_WRITE
            && let Some(diagnostics) = &diagnostics
        {
            let peer = peer.map_or_else(|| "unknown".to_owned(), |addr| addr.to_string());
            diagnostics.send(format!(
                "rvisor-infra-scheduler: writing a frame of {} bytes to the worker at {peer} took {took:?}",
                frame.len()
            ));
        }
        if written.is_err() {
            return;
        }
    }
}

/// Synchronously encode and write a single [`WorkerMessage`] directly to `stream`
/// (used for 1-RTT `JoinResponse` before the worker session is published).
///
/// Shuts down `stream` immediately on any write error so partial frames never linger.
pub fn write_worker_frame_sync<S: SyncWriteStream>(
    stream: &mut S,
    version: u16,
    msg: &WorkerMessage,
    correlation_id: u64,
    timeout: Duration,
) -> io::Result<()> {
    let bytes = msg
        .encode_frame_with_version(version, correlation_id)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let _ = stream.tcp_socket().set_write_timeout(Some(timeout));
    if let Err(err) = write_all_retry(stream, &bytes).and_then(|()| stream.flush()) {
        let _ = stream.tcp_socket().shutdown(Shutdown::Both);
        return Err(err);
    }
    Ok(())
}

/// Read the leading 4-byte protocol magic from `stream`, checking `stop` periodically.
///
/// When `handshake_deadline` is `Some(dl)`, returns `Err(TimedOut)` if the leading
/// magic does not arrive before `dl` (defending against silent TCP DoS).
/// When `handshake_deadline` is `None` (idle established worker connection), waits
/// until either bytes arrive, EOF occurs, or `stop` is signaled; once the first byte
/// arrives, the remaining 3 magic bytes must arrive within [`ACTIVE_FRAME_DEADLINE`].
pub fn read_leading_magic<S: PollReadStream>(
    stream: &mut S,
    stop: &AtomicBool,
    handshake_deadline: Option<Instant>,
) -> io::Result<Option<[u8; 4]>> {
    let mut first = [0u8; 1];
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        let poll = match handshake_deadline {
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "handshake deadline exceeded before protocol magic",
                    ));
                }
                dl.saturating_duration_since(now).min(IDLE_READ_POLL)
            }
            None => IDLE_READ_POLL,
        };
        match stream.poll_read(&mut first, poll) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }

    let rest_deadline =
        handshake_deadline.unwrap_or_else(|| Instant::now() + ACTIVE_FRAME_DEADLINE);
    let mut rest = [0u8; 3];
    read_exact_deadline(stream, &mut rest, rest_deadline, stop)?;
    Ok(Some([first[0], rest[0], rest[1], rest[2]]))
}

/// Read the remainder of a [`WorkerMessage`] frame on a stream after `b"RVSP"`
/// has been consumed, enforcing a cumulative `deadline` and checking `stop` across
/// every read tick (defending against slowloris mid-frame stalls).
pub fn read_worker_frame_after_magic_deadline<S: PollReadStream>(
    stream: &mut S,
    magic: [u8; 4],
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<(FrameHeader, WorkerMessage)> {
    let (hdr, payload) = read_worker_payload_after_magic_deadline(stream, magic, deadline, stop)?;
    Ok((hdr, decode_worker_payload(&hdr, &payload)?))
}

/// Decodes the payload of a frame whose header is `hdr`.
pub fn decode_worker_payload(hdr: &FrameHeader, payload: &[u8]) -> io::Result<WorkerMessage> {
    WorkerMessage::decode_payload(hdr.version, hdr.msg_type, payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))
}

fn read_worker_payload_after_magic_deadline<S: PollReadStream>(
    stream: &mut S,
    magic: [u8; 4],
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<(FrameHeader, Vec<u8>)> {
    if magic != FRAME_MAGIC {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid worker frame magic: {magic:?}"),
        ));
    }
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    hdr_buf[0..4].copy_from_slice(&magic);
    read_exact_deadline(stream, &mut hdr_buf[4..], deadline, stop)?;

    let hdr = FrameHeader::decode_worker(&hdr_buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame payload length {payload_len} exceeds limit {MAX_FRAME_PAYLOAD}"),
        ));
    }

    let mut payload = Vec::with_capacity(payload_len.min(INITIAL_FRAME_CAPACITY));
    let mut remaining = payload_len;
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    while remaining > 0 {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(ErrorKind::Interrupted, "scheduler shutdown"));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "frame read deadline exceeded mid-payload",
            ));
        }
        let poll = deadline
            .saturating_duration_since(now)
            .min(IDLE_READ_POLL)
            .max(Duration::from_millis(1));

        let to_read = remaining.min(chunk.len());
        match stream.poll_read(&mut chunk[..to_read], poll) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF mid-payload",
                ));
            }
            Ok(n) => {
                payload.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }

    Ok((hdr, payload))
}

/// Read the next worker frame on an established worker connection, undecoded, polling
/// `stop` while idle and enforcing [`ACTIVE_FRAME_DEADLINE`] once a frame begins.
///
/// Returns `Ok(None)` on clean EOF at a frame boundary or when `stop` is signaled.
pub fn read_worker_payload_polling<S: PollReadStream>(
    stream: &mut S,
    stop: &AtomicBool,
) -> io::Result<Option<(FrameHeader, Vec<u8>)>> {
    let Some(magic) = read_leading_magic(stream, stop, None)? else {
        return Ok(None);
    };
    let deadline = Instant::now() + ACTIVE_FRAME_DEADLINE;
    let frame = read_worker_payload_after_magic_deadline(stream, magic, deadline, stop)?;
    Ok(Some(frame))
}

/// Generic `Read` variant for reading a frame after `b"RVSP"` (used in tests).
pub fn read_worker_frame_after_magic<R: Read>(
    reader: &mut R,
    magic: [u8; 4],
) -> io::Result<(FrameHeader, WorkerMessage)> {
    if magic != FRAME_MAGIC {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("invalid worker frame magic: {magic:?}"),
        ));
    }
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    hdr_buf[0..4].copy_from_slice(&magic);
    read_exact_retry(reader, &mut hdr_buf[4..])?;

    let hdr = FrameHeader::decode_worker(&hdr_buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame payload length {payload_len} exceeds limit {MAX_FRAME_PAYLOAD}"),
        ));
    }

    let mut payload = Vec::with_capacity(payload_len.min(INITIAL_FRAME_CAPACITY));
    let mut remaining = payload_len;
    let mut chunk = [0u8; READ_CHUNK_SIZE];
    while remaining > 0 {
        let to_read = remaining.min(chunk.len());
        match reader.read(&mut chunk[..to_read]) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF mid-payload",
                ));
            }
            Ok(n) => {
                payload.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }

    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok((hdr, msg))
}

/// Write a single [`WorkerMessage`] frame at [`DEFAULT_FRAME_VERSION`].
#[allow(dead_code)]
pub fn write_worker_frame<W: Write>(
    writer: &mut W,
    msg: &WorkerMessage,
    correlation_id: u64,
) -> io::Result<()> {
    let bytes = msg
        .encode_frame_with_version(DEFAULT_FRAME_VERSION, correlation_id)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    write_all_retry(writer, &bytes)
}

fn read_exact_deadline<S: PollReadStream>(
    stream: &mut S,
    mut buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !buf.is_empty() {
        if stop.load(Ordering::Acquire) {
            return Err(io::Error::new(ErrorKind::Interrupted, "scheduler shutdown"));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "frame read deadline exceeded",
            ));
        }
        let poll = deadline
            .saturating_duration_since(now)
            .min(IDLE_READ_POLL)
            .max(Duration::from_millis(1));

        match stream.poll_read(buf, poll) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF mid-frame",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn read_exact_retry<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF mid-frame",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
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
                    "failed to write whole frame",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;

    use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

    fn stalled_queue() -> (Arc<WorkerOutbound>, TcpStream, WorkerMessage) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let ack = WorkerMessage::ExitAck {
            job_id: JobId::new(1, 2),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
        };
        (
            Arc::new(WorkerOutbound::new(stream, DEFAULT_FRAME_VERSION)),
            peer,
            ack,
        )
    }

    #[test]
    fn renewal_stall_a_full_run_starts_another_entry_and_delivers_every_ack_in_order() {
        let (outbound, mut peer, ack) = stalled_queue();
        let n = MAX_RUN_BYTES.div_ceil(ack.encode_frame(0).unwrap().len()) as u64;
        for i in 0..=n {
            outbound.enqueue_all(&[(ack.clone(), i)]).unwrap();
        }
        {
            let q = outbound.queue.lock().unwrap();
            assert_eq!(q.frames.len(), 2);
            assert!(q.frames[0].len() >= MAX_RUN_BYTES);
            assert_eq!(q.frames[1], ack.encode_frame(n).unwrap());
        }
        let stream = WorkerWriteHalf::Plain(outbound.stream.try_clone().unwrap());
        thread::scope(|scope| {
            scope.spawn(|| run_outbound_writer(stream, outbound.clone(), None));
            struct Close<'a>(&'a WorkerOutbound);
            impl Drop for Close<'_> {
                fn drop(&mut self) {
                    self.0.shutdown();
                }
            }
            let _close = Close(&outbound);
            for i in 0..=n {
                let mut magic = [0; 4];
                peer.read_exact(&mut magic).unwrap();
                let (hdr, msg) = read_worker_frame_after_magic(&mut peer, magic).unwrap();
                assert_eq!((hdr.correlation_id, msg), (i, ack.clone()));
            }
        });
    }

    #[test]
    fn renewal_stall_ack_runs_overflow_and_close_a_stalled_writers_connection() {
        let (outbound, mut peer, ack) = stalled_queue();
        let n = MAX_RUN_BYTES.div_ceil(ack.encode_frame(0).unwrap().len());
        let run = vec![(ack.clone(), 1); n];
        for _ in 0..MAX_OUTBOUND_FRAMES {
            outbound.enqueue_all(&run).unwrap();
        }
        let err = outbound.enqueue_all(&[(ack, 2)]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn renewal_stall_an_urgent_prepend_keeps_the_tail_run_open_at_capacity() {
        let (outbound, _peer, ack) = stalled_queue();
        for i in 0..MAX_OUTBOUND_FRAMES - 2 {
            outbound.enqueue(&ack, i as u64).unwrap();
        }
        outbound.enqueue_all(&[(ack.clone(), 254)]).unwrap();
        outbound.enqueue_urgent(&ack, 255).unwrap();
        outbound.enqueue_all(&[(ack.clone(), 256)]).unwrap();
        let q = outbound.queue.lock().unwrap();
        assert_eq!(q.frames.len(), MAX_OUTBOUND_FRAMES);
        assert_eq!(q.frames.front().unwrap(), &ack.encode_frame(255).unwrap());
        assert_eq!(
            q.frames.back().unwrap(),
            &[
                ack.encode_frame(254).unwrap(),
                ack.encode_frame(256).unwrap()
            ]
            .concat()
        );
    }

    #[test]
    fn renewal_stall_frame_write() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, addr) = listener.accept().unwrap();
        let (diagnostics, lines) = Diagnostics::channel();
        let (outbound, writer) = WorkerOutbound::spawn_with_diagnostics(
            stream,
            DEFAULT_FRAME_VERSION,
            Some(diagnostics),
        )
        .unwrap();
        let size = 16 * 1024 * 1024;
        outbound
            .queue
            .lock()
            .unwrap()
            .frames
            .push_back(vec![1; size]);
        outbound.cv.notify_one();
        let mut data = vec![0; size];
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer.read_exact(&mut data[..1]).unwrap();
        // Keep the peer from draining the frame for one production threshold.
        thread::sleep(SLOW_FRAME_WRITE);
        peer.read_exact(&mut data[1..]).unwrap();
        outbound.shutdown();
        writer.join().unwrap();
        let line = lines
            .recv_timeout(Duration::from_secs(5))
            .expect("slow frame line")
            .unwrap();
        let elapsed = line.strip_prefix(&format!("rvisor-infra-scheduler: writing a frame of {size} bytes to the worker at {addr} took ")).unwrap();
        assert!(elapsed.strip_suffix('s').unwrap().parse::<f64>().unwrap() >= 1.0);
    }

    #[test]
    fn read_after_magic_roundtrips_and_rejects_oversized_header() {
        let msg = WorkerMessage::ExitAck {
            job_id: JobId::new(1, 42),
            attempt: Attempt(2),
            epoch: PlacementEpoch(3),
        };
        let encoded = msg.encode_frame(99).unwrap();
        let magic: [u8; 4] = encoded[0..4].try_into().unwrap();
        let mut cursor = Cursor::new(&encoded[4..]);
        let (hdr, decoded) = read_worker_frame_after_magic(&mut cursor, magic).unwrap();
        assert_eq!(hdr.correlation_id, 99);
        assert_eq!(decoded, msg);

        // Craft an oversized payload_len header and verify immediate rejection without OOM.
        let mut bad = [0u8; FrameHeader::WIRE_LEN];
        bad[0..4].copy_from_slice(&FRAME_MAGIC);
        bad[4..6].copy_from_slice(&DEFAULT_FRAME_VERSION.to_le_bytes());
        bad[6..8].copy_from_slice(&1u16.to_le_bytes());
        bad[8..12].copy_from_slice(&(MAX_FRAME_PAYLOAD_LEN + 1).to_le_bytes());
        let mut bad_cursor = Cursor::new(&bad[4..]);
        let err = read_worker_frame_after_magic(&mut bad_cursor, FRAME_MAGIC).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn handshake_deadline_rejects_silent_tcp_peer_promptly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _silent_client = TcpStream::connect(addr).unwrap();
        let (mut server_stream, _) = listener.accept().unwrap();

        let stop = AtomicBool::new(false);
        let start = Instant::now();
        let err = read_leading_magic(
            &mut server_stream,
            &stop,
            Some(Instant::now() + Duration::from_millis(80)),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn mid_frame_deadline_rejects_slowloris_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (mut server_stream, _) = listener.accept().unwrap();

        // Send magic + partial header only, then stall.
        client.write_all(&FRAME_MAGIC).unwrap();
        client.write_all(&[1, 0, 1, 0]).unwrap();

        let stop = AtomicBool::new(false);
        let dl = Instant::now() + Duration::from_millis(120);
        let magic = read_leading_magic(&mut server_stream, &stop, Some(dl))
            .unwrap()
            .unwrap();
        assert_eq!(magic, FRAME_MAGIC);

        let err = read_worker_frame_after_magic_deadline(&mut server_stream, magic, dl, &stop)
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
    }
}
