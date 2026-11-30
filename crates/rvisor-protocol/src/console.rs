//! Console stream frames (`rvisor-console/1`): what flows both ways after an accepted
//! attach, between a client and the worker that holds a job's stdin and stdout pipes.
//!
//! A frame is `[type: u8][len: u32 LE][payload]` with `len <= CONSOLE_MAX_PAYLOAD`.
//! Either side skips a type it does not know. The API relays the bytes without
//! reading them.

use crate::WireError;
use crate::records::ExitReason;

/// Token of the HTTP/1.1 `Upgrade` header that selects this stream.
pub const CONSOLE_UPGRADE_PROTOCOL: &str = "rvisor-console/1";

/// Bytes of `[type][len]` before each payload.
pub const CONSOLE_FRAME_HEADER_LEN: usize = 5;

/// Largest payload of one frame.
pub const CONSOLE_MAX_PAYLOAD: usize = 65536;

/// Client to worker: bytes for guest fd 0.
pub const CONSOLE_STDIN: u8 = 1;
/// Client to worker: empty; the guest reads end of file once what was sent is consumed.
pub const CONSOLE_STDIN_EOF: u8 = 2;
/// Client to worker: `rows: u16 LE, cols: u16 LE`.
pub const CONSOLE_RESIZE: u8 = 3;
/// Worker to client: `offset: u64 LE` of the first output byte that follows. Sent first,
/// and again whenever the client fell behind what the worker still holds.
pub const CONSOLE_START: u8 = 16;
/// Worker to client: bytes the guest wrote.
pub const CONSOLE_OUTPUT: u8 = 17;
/// Worker to client: `reason: u8, code: i32 LE` of the exit record, after the last
/// output byte. The worker closes the stream after it.
pub const CONSOLE_EXIT: u8 = 18;

/// Header of a frame of `frame_type` carrying `len` payload bytes.
pub fn console_frame_header(frame_type: u8, len: usize) -> [u8; CONSOLE_FRAME_HEADER_LEN] {
    debug_assert!(len <= CONSOLE_MAX_PAYLOAD);
    let mut out = [0u8; CONSOLE_FRAME_HEADER_LEN];
    out[0] = frame_type;
    out[1..].copy_from_slice(&(len as u32).to_le_bytes());
    out
}

/// Split a frame header into `(type, payload_len)`; a length over
/// [`CONSOLE_MAX_PAYLOAD`] is a protocol error that ends the stream.
pub fn parse_console_frame_header(
    header: &[u8; CONSOLE_FRAME_HEADER_LEN],
) -> Result<(u8, usize), WireError> {
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    if len as usize > CONSOLE_MAX_PAYLOAD {
        return Err(WireError::FrameTooLarge {
            len,
            max: CONSOLE_MAX_PAYLOAD as u32,
        });
    }
    Ok((header[0], len as usize))
}

/// Append one whole frame to `out`.
pub fn put_console_frame(out: &mut Vec<u8>, frame_type: u8, payload: &[u8]) {
    out.extend_from_slice(&console_frame_header(frame_type, payload.len()));
    out.extend_from_slice(payload);
}

/// Payload of a [`CONSOLE_EXIT`] frame.
pub fn console_exit_payload(reason: ExitReason, code: i32) -> [u8; 5] {
    let mut out = [0u8; 5];
    out[0] = reason as u8;
    out[1..].copy_from_slice(&code.to_le_bytes());
    out
}

/// Decode the payload of a [`CONSOLE_EXIT`] frame.
pub fn parse_console_exit(payload: &[u8]) -> Result<(ExitReason, i32), WireError> {
    let bytes: [u8; 5] = payload.try_into().map_err(|_| WireError::BufferTooShort {
        expected: 5,
        actual: payload.len(),
    })?;
    let reason = match bytes[0] {
        0 => ExitReason::Exited,
        1 => ExitReason::Signaled,
        2 => ExitReason::Moved,
        3 => ExitReason::Killed,
        4 => ExitReason::Failed,
        v => {
            return Err(WireError::InvalidDiscriminant {
                field: "console_exit.reason",
                value: u64::from(v),
            });
        }
    };
    Ok((
        reason,
        i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]),
    ))
}
