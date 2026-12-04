#![forbid(unsafe_code)]

//! Framed binary I/O helpers for `rvisor_protocol::WorkerMessage` and
//! `rvisor_warden_control::WardenControlMessage`.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream};
use rvisor_protocol::{DEFAULT_FRAME_VERSION, FrameHeader, MAX_FRAME_PAYLOAD_LEN, WorkerMessage};
use rvisor_warden_control::WardenControlMessage;

/// Maximum permitted payload length on a wire frame (16 MiB).
pub const MAX_FRAME_PAYLOAD: usize = MAX_FRAME_PAYLOAD_LEN as usize;

/// Initial cap for frame buffer pre-allocation before payload bytes arrive.
const INITIAL_FRAME_CAPACITY: usize = 4096;

/// Bounded chunk size used when reading frame payloads incrementally.
const READ_CHUNK_SIZE: usize = 8192;

/// Access the underlying `TcpStream` of an mTLS 1.3 stream wrapper.
pub trait MtlsSocketRef: Read + Write {
    fn tcp_ref(&self) -> &TcpStream;
}

impl MtlsSocketRef for MtlsClientStream {
    fn tcp_ref(&self) -> &TcpStream {
        self.get_ref()
    }
}

impl MtlsSocketRef for MtlsServerStream {
    fn tcp_ref(&self) -> &TcpStream {
        self.get_ref()
    }
}

/// RAII guard that switches a `TcpStream` to non-blocking mode for a single
/// lock-held TLS read attempt and unconditionally restores blocking mode on drop
/// (before the enclosing TLS mutex is released).
struct NonBlockingGuard<'a> {
    sock: &'a TcpStream,
}

impl<'a> NonBlockingGuard<'a> {
    fn enter(sock: &'a TcpStream) -> io::Result<Self> {
        sock.set_nonblocking(true)?;
        Ok(Self { sock })
    }
}

impl Drop for NonBlockingGuard<'_> {
    fn drop(&mut self) {
        let _ = self.sock.set_nonblocking(false);
    }
}

/// Shared bidirectional mTLS 1.3 stream allowing one reader thread and multiple
/// concurrent writer threads without ever holding the TLS mutex across an idle
/// blocking socket read.
pub struct SharedMtlsStream<S: MtlsSocketRef> {
    raw_tcp: TcpStream,
    tls: Mutex<S>,
}

impl<S: MtlsSocketRef> SharedMtlsStream<S> {
    /// Wrap an established mTLS stream for concurrent read/write use.
    pub fn new(stream: S) -> io::Result<Arc<Self>> {
        let raw_tcp = stream.tcp_ref().try_clone()?;
        Ok(Arc::new(Self {
            raw_tcp,
            tls: Mutex::new(stream),
        }))
    }

    /// Return the cloned underlying `TcpStream` for lock-free socket metadata and
    /// timeout configuration.
    pub fn raw_tcp(&self) -> &TcpStream {
        &self.raw_tcp
    }

    /// Shut down both halves of the underlying TCP socket without acquiring the
    /// TLS mutex so blocked readers and writers wake immediately.
    pub fn shutdown(&self) {
        let _ = self.raw_tcp.shutdown(Shutdown::Both);
    }

    /// Write `bytes` completely and flush the TLS stream under the TLS mutex.
    pub fn write_all_flushed(&self, bytes: &[u8]) -> io::Result<()> {
        let mut guard = self.tls.lock().unwrap_or_else(|e| e.into_inner());
        write_all_retry(&mut *guard, bytes)?;
        loop {
            match guard.flush() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Read decrypted bytes without holding the TLS mutex while waiting for
    /// incoming network data.
    pub fn read_chunk(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut consecutive_peek_spins: u32 = 0;
        loop {
            let res = {
                let mut guard = self.tls.lock().unwrap_or_else(|e| e.into_inner());
                let _nb = NonBlockingGuard::enter(&self.raw_tcp)?;
                guard.read(buf)
            };
            match res {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let mut peek_buf = [0u8; 1];
                    match self.raw_tcp.peek(&mut peek_buf) {
                        Ok(0) => {
                            let final_res = {
                                let mut guard = self.tls.lock().unwrap_or_else(|e| e.into_inner());
                                let _nb = NonBlockingGuard::enter(&self.raw_tcp)?;
                                guard.read(buf)
                            };
                            return match final_res {
                                Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(0),
                                other => other,
                            };
                        }
                        Ok(_) => {
                            consecutive_peek_spins = consecutive_peek_spins.saturating_add(1);
                            if consecutive_peek_spins > 4 {
                                std::thread::sleep(Duration::from_millis(1));
                            } else if consecutive_peek_spins > 1 {
                                std::thread::yield_now();
                            }
                            continue;
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// [`Read`] adapter backed by a [`SharedMtlsStream`].
pub struct SharedMtlsReader<S: MtlsSocketRef> {
    shared: Arc<SharedMtlsStream<S>>,
}

impl<S: MtlsSocketRef> SharedMtlsReader<S> {
    pub fn new(shared: Arc<SharedMtlsStream<S>>) -> Self {
        Self { shared }
    }

    pub fn shared(&self) -> &Arc<SharedMtlsStream<S>> {
        &self.shared
    }
}

impl<S: MtlsSocketRef> Read for SharedMtlsReader<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.shared.read_chunk(buf)
    }
}

enum FrameWriterTransport {
    Plain {
        stream: TcpStream,
        write_lock: Mutex<()>,
    },
    MtlsClient(Arc<SharedMtlsStream<MtlsClientStream>>),
    MtlsServer(Arc<SharedMtlsStream<MtlsServerStream>>),
}

/// Thread-safe serialized writer for a plaintext or mTLS 1.3 TCP connection
/// carrying [`WorkerMessage`] frames.
pub struct FrameWriter {
    transport: FrameWriterTransport,
    protocol_version: u16,
}

impl FrameWriter {
    pub fn new(stream: TcpStream) -> Self {
        Self::with_protocol_version(stream, DEFAULT_FRAME_VERSION)
    }

    pub fn with_protocol_version(stream: TcpStream, protocol_version: u16) -> Self {
        Self {
            transport: FrameWriterTransport::Plain {
                stream,
                write_lock: Mutex::new(()),
            },
            protocol_version,
        }
    }

    pub fn with_mtls_client(
        stream: Arc<SharedMtlsStream<MtlsClientStream>>,
        protocol_version: u16,
    ) -> Self {
        Self {
            transport: FrameWriterTransport::MtlsClient(stream),
            protocol_version,
        }
    }

    pub fn with_mtls_server(
        stream: Arc<SharedMtlsStream<MtlsServerStream>>,
        protocol_version: u16,
    ) -> Self {
        Self {
            transport: FrameWriterTransport::MtlsServer(stream),
            protocol_version,
        }
    }

    /// Negotiated wire protocol version used when framing outbound messages.
    pub const fn protocol_version(&self) -> u16 {
        self.protocol_version
    }

    /// Configure the underlying socket's write timeout.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match &self.transport {
            FrameWriterTransport::Plain { stream, .. } => stream.set_write_timeout(timeout),
            FrameWriterTransport::MtlsClient(s) => s.raw_tcp().set_write_timeout(timeout),
            FrameWriterTransport::MtlsServer(s) => s.raw_tcp().set_write_timeout(timeout),
        }
    }

    /// Shut down both halves of the underlying socket without acquiring any write
    /// lock so any concurrent blocked read/write unblocks immediately during shutdown.
    pub fn shutdown(&self) {
        match &self.transport {
            FrameWriterTransport::Plain { stream, .. } => {
                let _ = stream.shutdown(Shutdown::Both);
            }
            FrameWriterTransport::MtlsClient(s) => s.shutdown(),
            FrameWriterTransport::MtlsServer(s) => s.shutdown(),
        }
    }

    /// Encode `msg` outside the lock and write the complete frame atomically at
    /// this writer's negotiated protocol version.
    pub fn send(&self, msg: &WorkerMessage, correlation_id: u64) -> io::Result<()> {
        self.send_with_version(self.protocol_version, msg, correlation_id)
    }

    /// Encode `msg` outside the lock and write the complete frame atomically at
    /// an explicit wire protocol `version`.
    pub fn send_with_version(
        &self,
        version: u16,
        msg: &WorkerMessage,
        correlation_id: u64,
    ) -> io::Result<()> {
        let bytes = msg
            .encode_frame_with_version(version, correlation_id)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        match &self.transport {
            FrameWriterTransport::Plain { stream, write_lock } => {
                let _guard = write_lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut writer = stream;
                write_all_retry(&mut writer, &bytes)
            }
            FrameWriterTransport::MtlsClient(s) => s.write_all_flushed(&bytes),
            FrameWriterTransport::MtlsServer(s) => s.write_all_flushed(&bytes),
        }
    }
}

/// Write a single [`WorkerMessage`] frame to `writer` at [`DEFAULT_FRAME_VERSION`].
pub fn write_worker_frame<W: Write>(
    writer: &mut W,
    msg: &WorkerMessage,
    correlation_id: u64,
) -> io::Result<()> {
    write_worker_frame_with_version(writer, DEFAULT_FRAME_VERSION, msg, correlation_id)
}

/// Write a single [`WorkerMessage`] frame to `writer` at an explicit supported
/// wire protocol `version` (used to frame `JoinRequest` at
/// `MIN_SUPPORTED_PROTOCOL_VERSION` so both `N` and `N - 1` control planes
/// decode it cleanly).
pub fn write_worker_frame_with_version<W: Write>(
    writer: &mut W,
    version: u16,
    msg: &WorkerMessage,
    correlation_id: u64,
) -> io::Result<()> {
    let bytes = msg
        .encode_frame_with_version(version, correlation_id)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    write_all_retry(writer, &bytes)
}

/// Read one [`WorkerMessage`] frame from `reader`.
///
/// Reads the payload incrementally in bounded chunks rather than eagerly
/// pre-allocating up to [`MAX_FRAME_PAYLOAD`] from an untrusted header.
///
/// Returns `Ok(None)` on a clean EOF at a frame boundary.
pub fn read_worker_frame<R: Read>(
    reader: &mut R,
) -> io::Result<Option<(FrameHeader, WorkerMessage)>> {
    let Some(hdr_buf) = read_exact_or_eof(reader, FrameHeader::WIRE_LEN)? else {
        return Ok(None);
    };
    let hdr = FrameHeader::decode_worker(&hdr_buf)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("frame payload length {payload_len} exceeds limit {MAX_FRAME_PAYLOAD}"),
        ));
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
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF mid-payload",
                ));
            }
            Ok(n) => {
                full.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }

    let decoded = WorkerMessage::decode_frame(&full)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(decoded))
}

/// Write a single [`WardenControlMessage`] frame to `writer` at [`DEFAULT_FRAME_VERSION`].
pub fn write_warden_frame<W: Write>(
    writer: &mut W,
    msg: &WardenControlMessage,
    correlation_id: u64,
) -> io::Result<()> {
    write_warden_frame_with_version(writer, DEFAULT_FRAME_VERSION, msg, correlation_id)
}

/// Write a single [`WardenControlMessage`] frame to `writer` at an explicit
/// negotiated wire protocol `version`.
pub fn write_warden_frame_with_version<W: Write>(
    writer: &mut W,
    version: u16,
    msg: &WardenControlMessage,
    correlation_id: u64,
) -> io::Result<()> {
    let bytes = msg
        .encode_frame_with_version(version, correlation_id)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    write_all_retry(writer, &bytes)
}

/// Outcome of reading a frame from a timeout-configured stream.
#[derive(Debug)]
pub enum FrameRead<T> {
    Frame(FrameHeader, T),
    Timeout,
    Eof,
}

/// Buffered incremental reader for [`WardenControlMessage`] frames.
///
/// Preserves partial reads across `WouldBlock`/`TimedOut` ticks so monitoring
/// loops can check child exit status and termination grace deadlines without
/// corrupting the byte stream.
#[derive(Default)]
pub struct WardenFrameReader {
    buf: Vec<u8>,
}

impl WardenFrameReader {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(256),
        }
    }

    /// Perform at most one underlying `read` syscall and return a decoded frame if
    /// the buffer now holds one, or `FrameRead::Timeout` if only partial bytes arrived
    /// (preserving them in the buffer) or the socket timed out.
    ///
    /// Supervising loops use this instead of [`Self::read_next`] so a peer trickling
    /// bytes faster than the socket read timeout cannot stall deadline checks (#2211).
    pub fn read_once<R: Read>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<FrameRead<WardenControlMessage>> {
        if let Some(frame) = self.try_decode_buffered()? {
            return Ok(FrameRead::Frame(frame.0, frame.1));
        }
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return Ok(FrameRead::Eof);
                    }
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "EOF mid-frame on warden control socket",
                    ));
                }
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    if let Some(frame) = self.try_decode_buffered()? {
                        return Ok(FrameRead::Frame(frame.0, frame.1));
                    }
                    return Ok(FrameRead::Timeout);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(FrameRead::Timeout);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Attempt to read and decode the next [`WardenControlMessage`] frame.
    pub fn read_next<R: Read>(
        &mut self,
        reader: &mut R,
    ) -> io::Result<FrameRead<WardenControlMessage>> {
        loop {
            if let Some(frame) = self.try_decode_buffered()? {
                return Ok(FrameRead::Frame(frame.0, frame.1));
            }
            let mut chunk = [0u8; 4096];
            match reader.read(&mut chunk) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return Ok(FrameRead::Eof);
                    }
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "EOF mid-frame on warden control socket",
                    ));
                }
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(FrameRead::Timeout);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn try_decode_buffered(&mut self) -> io::Result<Option<(FrameHeader, WardenControlMessage)>> {
        if self.buf.len() < FrameHeader::WIRE_LEN {
            return Ok(None);
        }
        let hdr = FrameHeader::decode(&self.buf[..FrameHeader::WIRE_LEN])
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let payload_len = hdr.payload_len as usize;
        if payload_len > MAX_FRAME_PAYLOAD {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("warden frame payload length {payload_len} exceeds limit"),
            ));
        }
        let total = FrameHeader::WIRE_LEN + payload_len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let decoded = WardenControlMessage::decode_frame(&self.buf[..total])
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        self.buf.drain(..total);
        Ok(Some(decoded))
    }
}

fn read_exact_or_eof<R: Read>(reader: &mut R, len: usize) -> io::Result<Option<Vec<u8>>> {
    let mut buf = vec![0u8; len];
    let mut read = 0;
    while read < len {
        match reader.read(&mut buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF mid-header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(Some(buf))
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
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct ChunkedReader {
        data: Vec<u8>,
        pos: usize,
        step: usize,
        timeout_every: usize,
        calls: usize,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.timeout_every > 0 && self.calls.is_multiple_of(self.timeout_every) {
                return Err(io::Error::new(ErrorKind::TimedOut, "simulated timeout"));
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = self.step.min(self.data.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn warden_frame_reader_survives_partial_reads_and_timeouts() {
        let mut wire = Vec::new();
        write_warden_frame(&mut wire, &WardenControlMessage::Ready, 7).unwrap();
        write_warden_frame(
            &mut wire,
            &WardenControlMessage::Error {
                code: 42,
                message: "boom".into(),
            },
            8,
        )
        .unwrap();

        let mut src = ChunkedReader {
            data: wire,
            pos: 0,
            step: 3,
            timeout_every: 2,
            calls: 0,
        };
        let mut reader = WardenFrameReader::new();
        let mut frames = Vec::new();
        loop {
            match reader.read_next(&mut src).unwrap() {
                FrameRead::Frame(h, m) => frames.push((h.correlation_id, m)),
                FrameRead::Timeout => continue,
                FrameRead::Eof => break,
            }
        }
        assert_eq!(
            frames,
            vec![
                (7, WardenControlMessage::Ready),
                (
                    8,
                    WardenControlMessage::Error {
                        code: 42,
                        message: "boom".into()
                    }
                ),
            ]
        );
    }

    #[test]
    fn warden_frame_reader_read_once_returns_after_partial_read_and_preserves_bytes() {
        let mut wire = Vec::new();
        write_warden_frame(&mut wire, &WardenControlMessage::Ready, 11).unwrap();
        write_warden_frame(&mut wire, &WardenControlMessage::RenewLeaseAck, 12).unwrap();

        let mut src = ChunkedReader {
            data: wire,
            pos: 0,
            step: 3,
            timeout_every: 0,
            calls: 0,
        };
        let mut reader = WardenFrameReader::new();
        let mut frames = Vec::new();
        let mut partial_ticks = 0usize;
        loop {
            let calls_before = src.calls;
            match reader.read_once(&mut src).unwrap() {
                FrameRead::Frame(h, m) => {
                    assert!(
                        src.calls - calls_before <= 1,
                        "read_once must perform at most one underlying read per pass"
                    );
                    frames.push((h.correlation_id, m));
                }
                FrameRead::Timeout => {
                    assert_eq!(
                        src.calls - calls_before,
                        1,
                        "partial read must return after exactly one read"
                    );
                    partial_ticks += 1;
                }
                FrameRead::Eof => break,
            }
        }
        assert!(
            partial_ticks > 0,
            "expected partial reads to yield control back to caller"
        );
        assert_eq!(
            frames,
            vec![
                (11, WardenControlMessage::Ready),
                (12, WardenControlMessage::RenewLeaseAck),
            ]
        );
    }

    #[test]
    fn worker_frame_roundtrip_eof() {
        let mut buf = Vec::new();
        let msg = WorkerMessage::ExitAck {
            job_id: rvisor_protocol::JobId::new(2, 99),
            attempt: rvisor_protocol::Attempt(1),
            epoch: rvisor_protocol::PlacementEpoch(3),
        };
        write_worker_frame(&mut buf, &msg, 55).unwrap();
        let mut cur = Cursor::new(buf);
        let (hdr, decoded) = read_worker_frame(&mut cur).unwrap().unwrap();
        assert_eq!(hdr.correlation_id, 55);
        assert_eq!(decoded, msg);
        assert!(read_worker_frame(&mut cur).unwrap().is_none());
    }
}
