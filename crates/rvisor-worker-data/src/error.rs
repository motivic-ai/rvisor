//! Error types and wire status codes for `rvisor-worker-data`.

use std::fmt;
use std::io;

use rvisor_protocol::wire::rvdr::{
    STATUS_DELIVERY_NOT_FOUND, STATUS_INTERNAL, STATUS_INVALID_REQUEST, STATUS_MESSAGE_TOO_LARGE,
    STATUS_NOT_FOUND, STATUS_OUTCOME_UNKNOWN, STATUS_PROTOCOL, STATUS_QUEUE_FULL,
    STATUS_UNAUTHORIZED, STATUS_UNSUPPORTED_VERSION, STATUS_UPSTREAM_UNAVAILABLE,
};
use rvisor_ring::RingError;

/// Compact wire status codes carried in `RVDR` error responses.
///
/// For a request the relay forwards upstream, every status but [`Self::OutcomeUnknown`] means
/// the data service did not apply it: it was refused here, or never completely written to an
/// upstream. A status the data service itself answered travels inside the `RVDT` reply, not here.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u16)]
pub enum StatusCode {
    InvalidRequest = STATUS_INVALID_REQUEST,
    NotFound = STATUS_NOT_FOUND,
    QueueFull = STATUS_QUEUE_FULL,
    DeliveryNotFound = STATUS_DELIVERY_NOT_FOUND,
    UnsupportedVersion = STATUS_UNSUPPORTED_VERSION,
    Protocol = STATUS_PROTOCOL,
    Unauthorized = STATUS_UNAUTHORIZED,
    UpstreamUnavailable = STATUS_UPSTREAM_UNAVAILABLE,
    MessageTooLarge = STATUS_MESSAGE_TOO_LARGE,
    Internal = STATUS_INTERNAL,
    /// A mutation may have taken effect locally or upstream, and its result cannot be delivered.
    OutcomeUnknown = STATUS_OUTCOME_UNKNOWN,
}

impl StatusCode {
    /// Convert a raw `u16` wire code into a [`StatusCode`].
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            STATUS_INVALID_REQUEST => Some(Self::InvalidRequest),
            STATUS_NOT_FOUND => Some(Self::NotFound),
            STATUS_QUEUE_FULL => Some(Self::QueueFull),
            STATUS_DELIVERY_NOT_FOUND => Some(Self::DeliveryNotFound),
            STATUS_UNSUPPORTED_VERSION => Some(Self::UnsupportedVersion),
            STATUS_PROTOCOL => Some(Self::Protocol),
            STATUS_UNAUTHORIZED => Some(Self::Unauthorized),
            STATUS_UPSTREAM_UNAVAILABLE => Some(Self::UpstreamUnavailable),
            STATUS_MESSAGE_TOO_LARGE => Some(Self::MessageTooLarge),
            STATUS_INTERNAL => Some(Self::Internal),
            STATUS_OUTCOME_UNKNOWN => Some(Self::OutcomeUnknown),
            _ => None,
        }
    }
}

/// Errors returned by worker-local shared-memory queues, bounded rings, and the data relay daemon.
#[derive(Debug)]
pub enum WorkerDataError {
    /// Operating-system or socket I/O error.
    Io(io::Error),
    /// Shared-memory `rvisor-ring` transport error.
    Ring(RingError),
    /// Invalid CLI flag or daemon configuration.
    InvalidConfig(String),
    /// Caller supplied invalid request arguments.
    InvalidRequest(String),
    /// Wire framing or handshake violation.
    Protocol(String),
    /// Peer failed `SO_PEERCRED` or authorization checks.
    Unauthorized(String),
    /// Requested ring or queue ID was not found.
    NotFound(String),
    /// Bounded queue has no free capacity.
    QueueFull,
    /// Queue delivery ID was unknown, already acked, or expired.
    DeliveryNotFound(u64),
    /// Ring consumer fell behind the bounded retention window.
    RingLagged {
        requested_seq: u64,
        earliest_seq: u64,
        tail_seq: u64,
    },
    /// Wire protocol version outside the supported `[min, max]` range.
    UnsupportedVersion { found: u16, min: u16, max: u16 },
    /// Payload or packed batch exceeds the configured ring `max_msg_len`.
    MessageTooLarge { len: usize, max: usize },
    /// Remote upstream relay hook is not installed on this daemon.
    UpstreamUnavailable(String),
    /// A mutation may have taken effect locally or upstream, and its result cannot be delivered.
    UpstreamOutcomeUnknown(String),
    /// Upstream relay returned an error.
    Upstream(String),
    /// Underlying queue/ring channel is closed.
    Closed,
    /// Blocking operation timed out.
    TimedOut,
}

impl WorkerDataError {
    /// Map this error to a compact `(StatusCode, message)` pair for `RVDR` error replies.
    pub fn to_wire(&self) -> (StatusCode, String) {
        match self {
            Self::InvalidRequest(m) | Self::InvalidConfig(m) => {
                (StatusCode::InvalidRequest, m.clone())
            }
            Self::NotFound(m) => (StatusCode::NotFound, m.clone()),
            Self::QueueFull => (StatusCode::QueueFull, "queue is full".into()),
            Self::DeliveryNotFound(id) => (
                StatusCode::DeliveryNotFound,
                format!("delivery {id} not found or expired"),
            ),
            Self::UnsupportedVersion { found, min, max } => (
                StatusCode::UnsupportedVersion,
                format!("unsupported RVDR version {found} (supported {min}..={max})"),
            ),
            Self::Protocol(m) => (StatusCode::Protocol, m.clone()),
            Self::Unauthorized(m) => (StatusCode::Unauthorized, m.clone()),
            Self::UpstreamUnavailable(m) => (StatusCode::UpstreamUnavailable, m.clone()),
            Self::UpstreamOutcomeUnknown(m) => (StatusCode::OutcomeUnknown, m.clone()),
            Self::MessageTooLarge { len, max } => (
                StatusCode::MessageTooLarge,
                format!("message length {len} exceeds max {max}"),
            ),
            Self::Ring(RingError::MessageTooLarge { len, max }) => (
                StatusCode::MessageTooLarge,
                format!("message length {len} exceeds max {max}"),
            ),
            other => (StatusCode::Internal, other.to_string()),
        }
    }
}

impl fmt::Display for WorkerDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "worker-data I/O error: {err}"),
            Self::Ring(err) => write!(f, "worker-data ring error: {err}"),
            Self::InvalidConfig(msg) => write!(f, "invalid worker-data config: {msg}"),
            Self::InvalidRequest(msg) => write!(f, "invalid worker-data request: {msg}"),
            Self::Protocol(msg) => write!(f, "worker-data protocol error: {msg}"),
            Self::Unauthorized(msg) => write!(f, "worker-data unauthorized: {msg}"),
            Self::NotFound(msg) => write!(f, "worker-data object not found: {msg}"),
            Self::QueueFull => f.write_str("worker-data queue is full"),
            Self::DeliveryNotFound(id) => {
                write!(f, "worker-data queue delivery {id} not found or expired")
            }
            Self::RingLagged {
                requested_seq,
                earliest_seq,
                tail_seq,
            } => write!(
                f,
                "ring reader lagged: requested_seq={requested_seq} < earliest_seq={earliest_seq} (tail_seq={tail_seq})"
            ),
            Self::UnsupportedVersion { found, min, max } => write!(
                f,
                "unsupported RVDR protocol version {found} (supported {min}..={max})"
            ),
            Self::MessageTooLarge { len, max } => {
                write!(f, "message length {len} exceeds maximum {max} bytes")
            }
            Self::UpstreamUnavailable(msg) => write!(f, "upstream data relay unavailable: {msg}"),
            Self::UpstreamOutcomeUnknown(msg) => {
                write!(f, "upstream data relay outcome unknown: {msg}")
            }
            Self::Upstream(msg) => write!(f, "upstream data relay error: {msg}"),
            Self::Closed => f.write_str("worker-data channel closed"),
            Self::TimedOut => f.write_str("worker-data operation timed out"),
        }
    }
}

impl std::error::Error for WorkerDataError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Ring(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for WorkerDataError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<RingError> for WorkerDataError {
    fn from(err: RingError) -> Self {
        match err {
            RingError::Closed => Self::Closed,
            RingError::TimedOut => Self::TimedOut,
            RingError::MessageTooLarge { len, max } => Self::MessageTooLarge { len, max },
            other => Self::Ring(other),
        }
    }
}
