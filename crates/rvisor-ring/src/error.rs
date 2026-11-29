//! Error types for `rvisor-ring`.

use core::fmt;
use std::io;

/// Errors returned by shared-memory ring, wakeup, fd-passing, and memfd operations.
#[derive(Debug)]
pub enum RingError {
    /// Underlying operating-system I/O error.
    Io(io::Error),
    /// Invalid configuration or argument supplied by the caller.
    InvalidConfig(&'static str),
    /// Message payload exceeds the ring's configured `max_msg_len`.
    MessageTooLarge { len: usize, max: usize },
    /// Ring buffer does not currently have enough free space for a non-blocking push.
    Full,
    /// Ring buffer does not currently have a message available for a non-blocking pop.
    Empty,
    /// Blocking push or pop timed out before becoming ready.
    TimedOut,
    /// Peer closed its end of the ring or Unix domain socket.
    Closed,
    /// Shared-memory header, indices, seals, or frame metadata failed integrity validation.
    ///
    /// Returned instead of panicking or causing UB when an untrusted peer corrupts shared memory.
    Corrupted(&'static str),
    /// Shared-memory ring or handshake version is outside the supported `[min, max]` range.
    UnsupportedVersion { found: u16, min: u16, max: u16 },
    /// Byte offset/length range is out of bounds or overflows.
    InvalidRange {
        offset: usize,
        len: usize,
        region_len: usize,
    },
    /// Backing file or memfd was shorter than expected (e.g. concurrently truncated by peer).
    Truncated { expected: usize, actual: usize },
    /// Handshake or `SCM_RIGHTS` control-socket protocol violation.
    Protocol(&'static str),
}

impl RingError {
    /// Returns `true` if this error indicates the ring is closed.
    pub const fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }

    /// Returns `true` if this error indicates peer-induced shared-memory corruption.
    pub const fn is_corrupted(&self) -> bool {
        matches!(self, Self::Corrupted(_))
    }

    /// Returns `true` if this error is a non-blocking `Full` or `Empty` status.
    pub const fn is_would_block(&self) -> bool {
        matches!(self, Self::Full | Self::Empty)
    }
}

impl fmt::Display for RingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "ring I/O error: {err}"),
            Self::InvalidConfig(msg) => write!(f, "invalid ring configuration: {msg}"),
            Self::MessageTooLarge { len, max } => {
                write!(f, "message length {len} exceeds maximum {max} bytes")
            }
            Self::Full => f.write_str("ring buffer is full"),
            Self::Empty => f.write_str("ring buffer is empty"),
            Self::TimedOut => f.write_str("ring operation timed out"),
            Self::Closed => f.write_str("ring peer closed"),
            Self::Corrupted(reason) => write!(f, "corrupted shared-memory ring: {reason}"),
            Self::UnsupportedVersion { found, min, max } => {
                write!(
                    f,
                    "unsupported ring version {found} (supported range: {min}..={max})"
                )
            }
            Self::InvalidRange {
                offset,
                len,
                region_len,
            } => write!(
                f,
                "invalid range [{offset}..+{len}] for region of {region_len} bytes"
            ),
            Self::Truncated { expected, actual } => {
                write!(
                    f,
                    "backing region truncated: expected {expected} bytes, got {actual}"
                )
            }
            Self::Protocol(reason) => write!(f, "ring protocol error: {reason}"),
        }
    }
}

impl std::error::Error for RingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for RingError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
