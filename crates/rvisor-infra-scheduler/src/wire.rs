//! Bounded framed binary I/O helpers for `rvisor_protocol::WorkerMessage`.
//!
//! Reads frame payloads incrementally in fixed chunks capped at
//! [`rvisor_protocol::MAX_FRAME_PAYLOAD_LEN`] so an untrusted header never
//! triggers an eager multi-megabyte allocation.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rvisor_protocol::{
    FRAME_MAGIC, FrameHeader, MAX_FRAME_PAYLOAD_LEN, PROTOCOL_VERSION, WorkerMessage,
};

/// Maximum permitted payload length on a wire frame (16 MiB).
pub const MAX_FRAME_PAYLOAD: usize = MAX_FRAME_PAYLOAD_LEN as usize;

/// Cap for initial frame buffer pre-allocation before payload bytes arrive.
const INITIAL_FRAME_CAPACITY: usize = 4096;

/// Bounded chunk size used when reading frame payloads incrementally.
const READ_CHUNK_SIZE: usize = 8192;

/// Short poll timeout while waiting for the first byte of a frame on an idle connection.
pub const IDLE_READ_POLL: Duration = Duration::from_millis(50);

/// Timeout applied once frame bytes have begun arriving and for outbound writes.
pub const ACTIVE_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Thread-safe serialized writer for a persistent worker TCP connection.
pub struct WorkerFrameWriter {
    stream: TcpStream,
    protocol_version: u16,
    write_lock: Mutex<()>,
}

impl WorkerFrameWriter {
    /// Wrap `stream` using `protocol_version` for all outbound frames.
    pub fn with_protocol_version(stream: TcpStream, protocol_version: u16) -> Self {
        Self {
            stream,
            protocol_version,
            write_lock: Mutex::new(()),
        }
    }

    /// Return the negotiated protocol version used by this writer.
    pub fn protocol_version(&self) -> u16 {
        self.protocol_version
    }

    /// Configure the underlying socket's write timeout.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    /// Shut down both halves of the underlying socket without acquiring
    /// `write_lock` so blocked reads and writes unblock promptly during shutdown
    /// or worker superseding.
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    /// Encode `msg` outside the write lock and transmit the full frame atomically.
    pub fn send(&self, msg: &WorkerMessage, correlation_id: u64) -> io::Result<()> {
        let bytes = msg
            .encode_frame_with_version(self.protocol_version, correlation_id)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut writer = &self.stream;
        write_all_retry(&mut writer, &bytes)
    }

    /// Execute `before_write` while holding the writer's serialization lock, then
    /// transmit `msg`.
    ///
    /// Used on the 1-RTT `join` path so the worker is inserted into the scheduler
    /// worker table *before* `JoinResponse` hits the wire while guaranteeing that
    /// `JoinResponse` is strictly the first outbound frame (any concurrent
    /// `SpawnBatch` waits for this lock).
    pub fn send_with_pre_hook<F>(
        &self,
        msg: &WorkerMessage,
        correlation_id: u64,
        before_write: F,
    ) -> io::Result<()>
    where
        F: FnOnce(),
    {
        let bytes = msg
            .encode_frame_with_version(self.protocol_version, correlation_id)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        before_write();
        let mut writer = &self.stream;
        write_all_retry(&mut writer, &bytes)
    }
}

/// Read the leading 4-byte protocol magic from `stream`, waking periodically to
/// check `stop`.
///
/// Returns `Ok(None)` on clean EOF before any byte arrives or when `stop` becomes
/// `true` while idle.
pub fn read_leading_magic(
    stream: &mut TcpStream,
    stop: &AtomicBool,
) -> io::Result<Option<[u8; 4]>> {
    let _ = stream.set_read_timeout(Some(IDLE_READ_POLL));
    let mut first = [0u8; 1];
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        match stream.read(&mut first) {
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

    let _ = stream.set_read_timeout(Some(ACTIVE_IO_TIMEOUT));
    let mut rest = [0u8; 3];
    read_exact_retry(stream, &mut rest)?;
    Ok(Some([first[0], rest[0], rest[1], rest[2]]))
}

/// Read the remainder of a [`WorkerMessage`] frame after the leading 4 magic bytes
/// (`b"RVSP"`) have already been consumed for connection multiplexing.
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
    decode_after_header(reader, hdr_buf)
}

/// Read the next [`WorkerMessage`] frame on an established worker TCP connection,
/// polling `stop` while idle so shutdown never blocks indefinitely.
///
/// Returns `Ok(None)` on clean EOF at a frame boundary or when `stop` is signaled
/// while idle.
pub fn read_worker_frame_polling(
    stream: &mut TcpStream,
    stop: &AtomicBool,
) -> io::Result<Option<(FrameHeader, WorkerMessage)>> {
    let Some(magic) = read_leading_magic(stream, stop)? else {
        return Ok(None);
    };
    let frame = read_worker_frame_after_magic(stream, magic)?;
    Ok(Some(frame))
}

fn decode_after_header<R: Read>(
    reader: &mut R,
    hdr_buf: [u8; FrameHeader::WIRE_LEN],
) -> io::Result<(FrameHeader, WorkerMessage)> {
    let hdr = FrameHeader::decode(&hdr_buf)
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

/// Write a single [`WorkerMessage`] frame using the default [`PROTOCOL_VERSION`].
#[allow(dead_code)]
pub fn write_worker_frame<W: Write>(
    writer: &mut W,
    msg: &WorkerMessage,
    correlation_id: u64,
) -> io::Result<()> {
    let bytes = msg
        .encode_frame_with_version(PROTOCOL_VERSION, correlation_id)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    write_all_retry(writer, &bytes)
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

    use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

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
        bad[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        bad[6..8].copy_from_slice(&1u16.to_le_bytes());
        bad[8..12].copy_from_slice(&(MAX_FRAME_PAYLOAD_LEN + 1).to_le_bytes());
        let mut bad_cursor = Cursor::new(&bad[4..]);
        let err = read_worker_frame_after_magic(&mut bad_cursor, FRAME_MAGIC).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}
