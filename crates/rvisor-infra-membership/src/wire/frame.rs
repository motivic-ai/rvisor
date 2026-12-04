//! `"RVMB"` frame header, stream-safe I/O readers/writers, and deadline-enforcing
//! TCP / mTLS transport framing.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_infra_svid::{MtlsClientStream, MtlsServerStream};
use rvisor_protocol::WireError;

use crate::error::MembershipError;

use super::codec::MembershipMessage;

/// 4-byte frame magic identifying membership RPC frames (`"RVMB"`).
pub const MEMBERSHIP_FRAME_MAGIC: [u8; 4] = rvisor_protocol::magic::MEMBERSHIP_FRAME_MAGIC;

/// Current `"RVMB"` wire protocol version.
///
/// Version 3 unconditionally encodes inline `gpu_classes` counts inside every
/// `HostProbe` and an explicit presence tag for `MarkCloudTerminated::expected_lease_term`;
/// older versions are refused.
pub const MEMBERSHIP_PROTOCOL_VERSION: u16 = 3;

/// Oldest `"RVMB"` wire protocol version accepted by this build.
pub const MIN_SUPPORTED_MEMBERSHIP_PROTOCOL_VERSION: u16 = 3;

/// Maximum permitted `"RVMB"` frame payload length (16 MiB).
pub const MAX_MEMBERSHIP_FRAME_PAYLOAD: u32 = 16 * 1024 * 1024;

/// Fixed 20-byte header preceding every `"RVMB"` frame.
pub const MEMBERSHIP_FRAME_HEADER_LEN: usize = 20;

/// Cap on upfront allocation when reading a frame payload off a stream.
const INITIAL_READ_CAP: usize = 64 * 1024;

/// Maximum socket read slice while polling for `stop` or enforcing a monotonic deadline.
const DEADLINE_POLL_SLICE: Duration = Duration::from_millis(50);

/// Chunk size used when streaming payloads under a per-frame deadline.
const STREAM_SCRATCH_LEN: usize = 16 * 1024;

/// Returns `true` if `version` is within the supported `"RVMB"` version window.
pub const fn is_supported_membership_version(version: u16) -> bool {
    version >= MIN_SUPPORTED_MEMBERSHIP_PROTOCOL_VERSION && version <= MEMBERSHIP_PROTOCOL_VERSION
}

/// Fixed 20-byte binary header preceding every [`MembershipMessage`].
///
/// Layout (little-endian):
/// - `0..4`: `MEMBERSHIP_FRAME_MAGIC` (`b"RVMB"`)
/// - `4..6`: `version: u16`
/// - `6..8`: `msg_type: u16`
/// - `8..12`: `payload_len: u32`
/// - `12..20`: `correlation_id: u64`
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MembershipFrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
    pub correlation_id: u64,
}

impl MembershipFrameHeader {
    pub const WIRE_LEN: usize = MEMBERSHIP_FRAME_HEADER_LEN;

    pub fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..4].copy_from_slice(&MEMBERSHIP_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.correlation_id.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().unwrap();
        let rest: [u8; 16] = bytes[4..20].try_into().unwrap();
        Self::decode_after_magic(magic, &rest)
    }

    pub fn decode_after_magic(magic: [u8; 4], rest: &[u8; 16]) -> Result<Self, WireError> {
        if magic != MEMBERSHIP_FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(rest[0..2].try_into().unwrap());
        if !is_supported_membership_version(version) {
            return Err(WireError::UnsupportedVersion(version));
        }
        let msg_type = u16::from_le_bytes(rest[2..4].try_into().unwrap());
        let payload_len = u32::from_le_bytes(rest[4..8].try_into().unwrap());
        if payload_len > MAX_MEMBERSHIP_FRAME_PAYLOAD {
            return Err(WireError::FrameTooLarge {
                len: payload_len,
                max: MAX_MEMBERSHIP_FRAME_PAYLOAD,
            });
        }
        let correlation_id = u64::from_le_bytes(rest[8..16].try_into().unwrap());
        Ok(Self {
            version,
            msg_type,
            payload_len,
            correlation_id,
        })
    }
}

/// Write a framed `"RVMB"` [`MembershipMessage`] to `writer`.
pub fn write_membership_frame<W: Write>(
    writer: &mut W,
    correlation_id: u64,
    msg: &MembershipMessage,
) -> Result<(), MembershipError> {
    let bytes = msg.encode_frame(correlation_id)?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Stream-safely read one framed `"RVMB"` [`MembershipMessage`] from `reader`.
///
/// Validates header magic, version, and [`MAX_MEMBERSHIP_FRAME_PAYLOAD`] BEFORE
/// allocating, caps initial buffer allocation at 64 KiB, and reads via
/// `reader.take(payload_len)` so spoofed headers never trigger upfront OOM.
pub fn read_membership_frame<R: Read>(
    reader: &mut R,
) -> Result<(MembershipFrameHeader, MembershipMessage), MembershipError> {
    let mut hdr_buf = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];
    reader.read_exact(&mut hdr_buf)?;
    let header = MembershipFrameHeader::decode(&hdr_buf)?;
    read_membership_payload(reader, header)
}

/// Read the payload for an already-decoded [`MembershipFrameHeader`] stream-safely.
pub fn read_membership_payload<R: Read>(
    reader: &mut R,
    header: MembershipFrameHeader,
) -> Result<(MembershipFrameHeader, MembershipMessage), MembershipError> {
    if header.payload_len > MAX_MEMBERSHIP_FRAME_PAYLOAD {
        return Err(MembershipError::FrameTooLarge {
            len: header.payload_len,
            max: MAX_MEMBERSHIP_FRAME_PAYLOAD,
        });
    }
    let payload_len = header.payload_len as usize;
    let mut payload = Vec::with_capacity(payload_len.min(INITIAL_READ_CAP));
    let mut limited = reader.take(payload_len as u64);
    let n = limited.read_to_end(&mut payload)?;
    if n < payload_len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("truncated RVMB payload: expected {payload_len} bytes, got {n}"),
        )
        .into());
    }
    let msg = MembershipMessage::decode_payload(header.version, header.msg_type, &payload)?;
    Ok((header, msg))
}

/// Internal transport stream supporting both plaintext TCP and mTLS 1.3 streams.
pub(crate) enum MembershipIo {
    Plain(TcpStream),
    MtlsServer(Box<MtlsServerStream>),
    MtlsClient(Box<MtlsClientStream>),
}

impl MembershipIo {
    pub(crate) fn tcp_ref(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::MtlsServer(s) => s.get_ref(),
            Self::MtlsClient(s) => s.get_ref(),
        }
    }

    pub(crate) fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.tcp_ref().set_read_timeout(dur)
    }

    pub(crate) fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.tcp_ref().set_write_timeout(dur)
    }

    pub(crate) fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.tcp_ref().set_nodelay(nodelay)
    }

    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.tcp_ref().shutdown(how)
    }
}

impl Read for MembershipIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::MtlsServer(s) => s.read(buf),
            Self::MtlsClient(s) => s.read(buf),
        }
    }
}

impl Write for MembershipIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::MtlsServer(s) => s.write(buf),
            Self::MtlsClient(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::MtlsServer(s) => s.flush(),
            Self::MtlsClient(s) => s.flush(),
        }
    }
}

/// Error returned by [`read_tcp_frame_with_deadlines`], separating a clean
/// pre-frame idle timeout (byte 0 never arrived; TCP stream still synchronized)
/// from fatal mid-frame timeouts/errors that desynchronize the stream.
pub(crate) enum TcpFrameReadError {
    /// `idle_timeout` expired before byte 0 of the next frame arrived.
    IdleTimeout,
    /// Shutdown signal (`stop`) observed before byte 0 arrived.
    Stopped,
    /// Mid-frame timeout (total `frame_timeout` exceeded), EOF, I/O error,
    /// or wire framing error; caller MUST disconnect/poison the stream.
    Fatal(MembershipError),
}

/// Read one `"RVMB"` frame from a blocking [`MembershipIo`] stream with:
/// - optional `idle_timeout` waiting for byte 0 of the header, and
/// - a strict total monotonic `frame_timeout` once byte 0 arrives (covering
///   remaining header bytes and the full payload) so 1-byte-per-tick slowloris
///   attacks cannot hold connections open indefinitely.
pub(crate) fn read_tcp_frame_with_deadlines(
    stream: &mut MembershipIo,
    idle_timeout: Option<Duration>,
    frame_timeout: Duration,
    stop: Option<&AtomicBool>,
) -> Result<(MembershipFrameHeader, MembershipMessage), TcpFrameReadError> {
    let mut hdr_buf = [0u8; MEMBERSHIP_FRAME_HEADER_LEN];

    // Phase A: wait for byte 0 under `idle_timeout` (stream remains synchronized on timeout).
    let idle_deadline = idle_timeout.and_then(|d| Instant::now().checked_add(d));
    loop {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(TcpFrameReadError::Stopped);
        }
        let read_to = match idle_deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(TcpFrameReadError::IdleTimeout);
                }
                let slice = if stop.is_some() {
                    rem.min(DEADLINE_POLL_SLICE)
                } else {
                    rem
                };
                Some(slice.max(Duration::from_millis(1)))
            }
            None => stop.map(|_| DEADLINE_POLL_SLICE),
        };
        stream
            .set_read_timeout(read_to)
            .map_err(|e| TcpFrameReadError::Fatal(e.into()))?;

        match stream.read(&mut hdr_buf[0..1]) {
            Ok(0) => {
                return Err(TcpFrameReadError::Fatal(
                    io::Error::new(ErrorKind::UnexpectedEof, "peer closed RVMB stream").into(),
                ));
            }
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => return Err(TcpFrameReadError::Fatal(e.into())),
        }
    }

    // Phase B: first byte arrived -> enforce one hard monotonic `frame_timeout` across
    // the remaining 19 header bytes AND the entire payload.
    let frame_deadline = Instant::now().checked_add(frame_timeout);
    read_exact_deadline(stream, &mut hdr_buf[1..], frame_deadline, stop)?;

    let header = MembershipFrameHeader::decode(&hdr_buf)
        .map_err(|e| TcpFrameReadError::Fatal(MembershipError::from(e)))?;

    let payload_len = header.payload_len as usize;
    let mut payload = Vec::with_capacity(payload_len.min(INITIAL_READ_CAP));
    let mut scratch = [0u8; STREAM_SCRATCH_LEN];
    while payload.len() < payload_len {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(TcpFrameReadError::Fatal(MembershipError::Stopped));
        }
        let read_to = remaining_frame_slice(frame_deadline, stop)?;
        stream
            .set_read_timeout(read_to)
            .map_err(|e| TcpFrameReadError::Fatal(e.into()))?;
        let want = (payload_len - payload.len()).min(scratch.len());
        match stream.read(&mut scratch[..want]) {
            Ok(0) => {
                return Err(TcpFrameReadError::Fatal(
                    io::Error::new(
                        ErrorKind::UnexpectedEof,
                        format!(
                            "truncated RVMB payload: expected {payload_len} bytes, got {}",
                            payload.len()
                        ),
                    )
                    .into(),
                ));
            }
            Ok(n) => payload.extend_from_slice(&scratch[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => return Err(TcpFrameReadError::Fatal(e.into())),
        }
    }

    let msg = MembershipMessage::decode_payload(header.version, header.msg_type, &payload)
        .map_err(|e| TcpFrameReadError::Fatal(MembershipError::from(e)))?;
    Ok((header, msg))
}

fn remaining_frame_slice(
    frame_deadline: Option<Instant>,
    stop: Option<&AtomicBool>,
) -> Result<Option<Duration>, TcpFrameReadError> {
    match frame_deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(TcpFrameReadError::Fatal(MembershipError::Timeout));
            }
            let slice = if stop.is_some() {
                rem.min(DEADLINE_POLL_SLICE)
            } else {
                rem
            };
            Ok(Some(slice.max(Duration::from_millis(1))))
        }
        None => Ok(stop.map(|_| DEADLINE_POLL_SLICE)),
    }
}

fn read_exact_deadline(
    stream: &mut MembershipIo,
    buf: &mut [u8],
    frame_deadline: Option<Instant>,
    stop: Option<&AtomicBool>,
) -> Result<(), TcpFrameReadError> {
    let mut offset = 0usize;
    while offset < buf.len() {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(TcpFrameReadError::Fatal(MembershipError::Stopped));
        }
        let read_to = remaining_frame_slice(frame_deadline, stop)?;
        stream
            .set_read_timeout(read_to)
            .map_err(|e| TcpFrameReadError::Fatal(e.into()))?;
        match stream.read(&mut buf[offset..]) {
            Ok(0) => {
                return Err(TcpFrameReadError::Fatal(
                    io::Error::new(ErrorKind::UnexpectedEof, "truncated RVMB header").into(),
                ));
            }
            Ok(n) => offset += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => return Err(TcpFrameReadError::Fatal(e.into())),
        }
    }
    Ok(())
}
