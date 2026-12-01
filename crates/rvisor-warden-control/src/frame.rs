//! Bounded framed encoding and decoding for [`WardenControlMessage`].

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use rvisor_protocol::{FRAME_MAGIC, FrameHeader, WardenControlMessage, WireError};

use crate::error::{ControlError, FrameError};

/// Default maximum payload length (64 KiB) accepted on the warden control socket.
///
/// Covers all control messages and bounds per-frame allocations against oversized
/// or malformed headers.
pub const DEFAULT_MAX_FRAME_PAYLOAD_LEN: usize = 2 * rvisor_protocol::MAX_EXEC_OUTPUT_BYTES + 64;

/// Encode and write one framed [`WardenControlMessage`] to `writer`, preserving `correlation_id`.
pub fn write_frame<W: Write>(
    writer: &mut W,
    correlation_id: u64,
    msg: &WardenControlMessage,
) -> Result<(), ControlError> {
    let frame = msg.encode_frame(correlation_id)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Read one framed [`WardenControlMessage`] from `reader`, rejecting payloads larger
/// than `max_payload_len` before allocating payload storage.
///
/// Returns `Ok(None)` on a clean EOF before any header byte was read.
pub fn read_frame<R: Read>(
    reader: &mut R,
    max_payload_len: usize,
) -> Result<Option<(FrameHeader, WardenControlMessage)>, FrameError> {
    read_frame_internal(reader, max_payload_len, None, || false)
}

/// Server-internal cancellable frame reader.
///
/// Idle connections waiting for the first byte of the next frame tolerate
/// `WouldBlock`/`TimedOut` indefinitely (polling `is_shutdown` between timeouts).
/// Once the first byte of a frame arrives, the remaining header and payload bytes
/// must complete within `frame_read_timeout`.
pub(crate) fn read_frame_cancellable<R: Read, F: Fn() -> bool>(
    reader: &mut R,
    max_payload_len: usize,
    frame_read_timeout: Duration,
    is_shutdown: F,
) -> Result<Option<(FrameHeader, WardenControlMessage)>, FrameError> {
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
) -> Result<Option<(FrameHeader, WardenControlMessage)>, FrameError> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read_so_far = 0usize;
    let mut frame_started_at: Option<Instant> = None;

    while read_so_far < FrameHeader::WIRE_LEN {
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
                if let (Some(limit), Some(started)) = (frame_read_timeout, frame_started_at) {
                    if started.elapsed() >= limit {
                        return Err(FrameError::ReadTimeout {
                            correlation_id: None,
                        });
                    }
                    continue;
                }
                if frame_read_timeout.is_some() {
                    // Idle between frames: keep waiting until bytes arrive or server shuts down.
                    continue;
                }
                return Err(FrameError::Io(err));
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
    let started = frame_started_at.unwrap_or_else(Instant::now);
    while payload_read < payload_len {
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
                if let Some(limit) = frame_read_timeout {
                    if started.elapsed() >= limit {
                        return Err(FrameError::ReadTimeout {
                            correlation_id: Some(header.correlation_id),
                        });
                    }
                    continue;
                }
                return Err(FrameError::Io(err));
            }
            Err(err) => return Err(FrameError::Io(err)),
        }
    }

    match WardenControlMessage::decode_frame(&frame) {
        Ok(decoded) => Ok(Some(decoded)),
        Err(source) => Err(decode_wire_err(header, source)),
    }
}

fn decode_wire_err(header: FrameHeader, source: WireError) -> FrameError {
    FrameError::InvalidPayload { header, source }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use rvisor_protocol::{PROTOCOL_VERSION, WardenStatus, WardenTerminate};

    use super::*;

    #[test]
    fn roundtrip_and_clean_eof() {
        let mut wire = Vec::new();
        write_frame(&mut wire, 42, &WardenControlMessage::QueryStatus).unwrap();
        write_frame(
            &mut wire,
            99,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 2500 }),
        )
        .unwrap();

        let mut cursor = Cursor::new(wire);
        let (h1, m1) = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .unwrap()
            .unwrap();
        assert_eq!(h1.correlation_id, 42);
        assert_eq!(m1, WardenControlMessage::QueryStatus);

        let (h2, m2) = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
            .unwrap()
            .unwrap();
        assert_eq!(h2.correlation_id, 99);
        assert_eq!(
            m2,
            WardenControlMessage::Terminate(WardenTerminate { grace_ms: 2500 })
        );

        assert!(
            read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_oversized_payload_before_reading_body() {
        let hdr = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 104,
            payload_len: u32::MAX,
            correlation_id: 777,
        };
        let mut cursor = Cursor::new(hdr.encode().to_vec());
        let err = read_frame(&mut cursor, DEFAULT_MAX_FRAME_PAYLOAD_LEN).unwrap_err();
        assert!(matches!(
            err,
            FrameError::PayloadTooLarge {
                correlation_id: 777,
                payload_len: u32::MAX,
                max_payload_len: DEFAULT_MAX_FRAME_PAYLOAD_LEN
            }
        ));
        assert!(!err.framing_intact());
    }

    #[test]
    fn rejects_bad_magic_and_unsupported_version() {
        let mut bad_magic = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 104,
            payload_len: 0,
            correlation_id: 55,
        }
        .encode();
        bad_magic[0..4].copy_from_slice(b"NOPE");
        let err = read_frame(&mut Cursor::new(bad_magic), 1024).unwrap_err();
        assert!(matches!(
            err,
            FrameError::InvalidHeader {
                correlation_id: 0,
                source: WireError::InvalidMagic(_)
            }
        ));

        let bad_ver = FrameHeader {
            version: PROTOCOL_VERSION + 99,
            msg_type: 104,
            payload_len: 0,
            correlation_id: 55,
        }
        .encode();
        let err = read_frame(&mut Cursor::new(bad_ver), 1024).unwrap_err();
        assert!(matches!(
            err,
            FrameError::InvalidHeader {
                correlation_id: 55,
                source: WireError::UnsupportedVersion(_)
            }
        ));
    }

    #[test]
    fn rejects_truncated_header_and_payload() {
        let mut cursor = Cursor::new(vec![b'R', b'V', b'S']);
        let err = read_frame(&mut cursor, 1024).unwrap_err();
        assert!(matches!(
            err,
            FrameError::Truncated {
                correlation_id: None,
                expected: FrameHeader::WIRE_LEN,
                actual: 3
            }
        ));

        let hdr = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 103,
            payload_len: 4,
            correlation_id: 123,
        };
        let mut bytes = hdr.encode().to_vec();
        bytes.extend_from_slice(&[1, 2]);
        let err = read_frame(&mut Cursor::new(bytes), 1024).unwrap_err();
        assert!(matches!(
            err,
            FrameError::Truncated {
                correlation_id: Some(123),
                expected: 24,
                actual: 22
            }
        ));
    }

    #[test]
    fn invalid_payload_keeps_framing_intact() {
        let bad_hdr = FrameHeader {
            version: PROTOCOL_VERSION,
            msg_type: 999,
            payload_len: 3,
            correlation_id: 88,
        };
        let mut wire = bad_hdr.encode().to_vec();
        wire.extend_from_slice(&[1, 2, 3]);
        write_frame(
            &mut wire,
            89,
            &WardenControlMessage::Status(WardenStatus::Running),
        )
        .unwrap();

        let mut cursor = Cursor::new(wire);
        let err = read_frame(&mut cursor, 1024).unwrap_err();
        assert!(err.framing_intact());
        assert_eq!(err.correlation_id(), 88);

        let (hdr, msg) = read_frame(&mut cursor, 1024).unwrap().unwrap();
        assert_eq!(hdr.correlation_id, 89);
        assert_eq!(msg, WardenControlMessage::Status(WardenStatus::Running));
    }
}
