//! Bounded framed encoding and decoding for [`RuntimeControlMessage`].

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use rvisor_protocol::{FRAME_MAGIC, FrameHeader, RuntimeControlMessage, WireError};

use crate::error::{ControlError, FrameError};

/// Default maximum payload length accepted on the warden control socket.
///
/// Accommodates bounded exec output slices, filesystem chunks, and their wire headers.
pub const DEFAULT_MAX_FRAME_PAYLOAD_LEN: usize = 2 * rvisor_protocol::MAX_EXEC_OUTPUT_BYTES + 1024;

/// Encode and write one framed [`RuntimeControlMessage`] to `writer`, preserving `correlation_id`.
pub fn write_frame<W: Write>(
    writer: &mut W,
    correlation_id: u64,
    msg: &RuntimeControlMessage,
) -> Result<(), ControlError> {
    let frame = msg.encode_frame(correlation_id)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Read one framed [`RuntimeControlMessage`] from `reader`, rejecting payloads larger
/// than `max_payload_len` before allocating payload storage.
///
/// Returns `Ok(None)` on a clean EOF before any header byte was read.
pub fn read_frame<R: Read>(
    reader: &mut R,
    max_payload_len: usize,
) -> Result<Option<(FrameHeader, RuntimeControlMessage)>, FrameError> {
    read_frame_internal(reader, max_payload_len, None, || false)
}

/// Server-internal cancellable frame reader.
///
/// Idle connections waiting for the first byte of the next frame tolerate
/// `WouldBlock`/`TimedOut` indefinitely (polling `is_shutdown` between timeouts).
/// Once the first byte of a frame arrives, no read for the rest of it starts after
/// `frame_read_timeout`, however the earlier reads ended: the frame is given up at most
/// one receive timeout of `reader` past the limit.
pub(crate) fn read_frame_cancellable<R: Read, F: Fn() -> bool>(
    reader: &mut R,
    max_payload_len: usize,
    frame_read_timeout: Duration,
    is_shutdown: F,
) -> Result<Option<(FrameHeader, RuntimeControlMessage)>, FrameError> {
    read_frame_internal(
        reader,
        max_payload_len,
        Some(frame_read_timeout),
        is_shutdown,
    )
}

fn read_frame_internal<R: Read, F: Fn() -> bool>(
    reader: &mut R,
    max_payload_len: usize,
    frame_read_timeout: Option<Duration>,
    is_shutdown: F,
) -> Result<Option<(FrameHeader, RuntimeControlMessage)>, FrameError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read_so_far = 0usize;
    let mut frame_started_at: Option<Instant> = None;
    let late = |started: Option<Instant>| {
        frame_read_timeout.is_some_and(|limit| started.is_some_and(|s| s.elapsed() >= limit))
    };

    while read_so_far < FrameHeader::WIRE_LEN {
        if late(frame_started_at) {
            return Err(FrameError::ReadTimeout {
                correlation_id: None,
            });
        }
        match reader.read(&mut hdr_buf[read_so_far..]) {
            Ok(0) => {
                if read_so_far == 0 {
                    return Ok(None);
                }
                return Err(FrameError::Truncated {
                    correlation_id: None,
                    expected: FrameHeader::WIRE_LEN,
                    actual: read_so_far,
                });
            }
            Ok(n) => {
                if frame_started_at.is_none() {
                    frame_started_at = Some(Instant::now());
                }
                read_so_far += n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if is_shutdown() {
                    return Ok(None);
                }
                if frame_read_timeout.is_none() {
                    return Err(FrameError::Io(err));
                }
            }
            Err(err) => return Err(FrameError::Io(err)),
        }
    }

    let header = match FrameHeader::decode(&hdr_buf) {
        Ok(h) => h,
        Err(WireError::FrameTooLarge { len, .. }) => {
            let correlation_id = u64::from_le_bytes(hdr_buf[12..20].try_into().unwrap());
            return Err(FrameError::PayloadTooLarge {
                correlation_id,
                payload_len: len,
                max_payload_len,
            });
        }
        Err(source) => {
            // If magic matched (e.g., UnsupportedVersion), preserve correlation_id from header.
            let correlation_id = if hdr_buf[0..4] == FRAME_MAGIC {
                u64::from_le_bytes(hdr_buf[12..20].try_into().unwrap())
            } else {
                0
            };
            return Err(FrameError::InvalidHeader {
                correlation_id,
                source,
            });
        }
    };

    let payload_len =
        usize::try_from(header.payload_len).map_err(|_| FrameError::PayloadTooLarge {
            correlation_id: header.correlation_id,
            payload_len: header.payload_len,
            max_payload_len,
        })?;

    if payload_len > max_payload_len {
        return Err(FrameError::PayloadTooLarge {
            correlation_id: header.correlation_id,
            payload_len: header.payload_len,
            max_payload_len,
        });
    }

    let total_len =
        FrameHeader::WIRE_LEN
            .checked_add(payload_len)
            .ok_or(FrameError::PayloadTooLarge {
                correlation_id: header.correlation_id,
                payload_len: header.payload_len,
                max_payload_len,
            })?;

    let mut frame = vec![0u8; total_len];
    frame[..FrameHeader::WIRE_LEN].copy_from_slice(&hdr_buf);

    let mut payload_read = 0usize;
    while payload_read < payload_len {
        if late(frame_started_at) {
            return Err(FrameError::ReadTimeout {
                correlation_id: Some(header.correlation_id),
            });
        }
        match reader.read(&mut frame[FrameHeader::WIRE_LEN + payload_read..]) {
            Ok(0) => {
                return Err(FrameError::Truncated {
                    correlation_id: Some(header.correlation_id),
                    expected: total_len,
                    actual: FrameHeader::WIRE_LEN + payload_read,
                });
            }
            Ok(n) => {
                payload_read += n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if is_shutdown() {
                    return Ok(None);
                }
                if frame_read_timeout.is_none() {
                    return Err(FrameError::Io(err));
                }
            }
            Err(err) => return Err(FrameError::Io(err)),
        }
    }

    match RuntimeControlMessage::decode_frame(&frame) {
        Ok(decoded) => Ok(Some(decoded)),
        Err(source) => Err(decode_wire_err(header, source)),
    }
}

fn decode_wire_err(header: FrameHeader, source: WireError) -> FrameError {
    FrameError::InvalidPayload { header, source }
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod tests;
