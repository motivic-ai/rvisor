//! Error types for `rvisor-warden-data`.

use std::fmt;
use std::io;

use rvisor_lease::{FencingToken, WireError};
use rvisor_ring::RingError;

use super::proto::{
    MIN_WORKER_DATA_PROTO_VERSION, STATUS_DELIVERY_NOT_FOUND, STATUS_INTERNAL,
    STATUS_INVALID_REQUEST, STATUS_MESSAGE_TOO_LARGE, STATUS_NOT_FOUND, STATUS_OUTCOME_UNKNOWN,
    STATUS_PROTOCOL, STATUS_QUEUE_FULL, STATUS_UNAUTHORIZED, STATUS_UNSUPPORTED_VERSION,
    STATUS_UPSTREAM_UNAVAILABLE, WORKER_DATA_PROTO_VERSION,
};

/// Errors returned by [`super::client::WardenDataClient`], [`super::guardian::LeaseGuardian`],
/// and [`super::snapshot::DataSessionSnapshot`].
#[derive(Debug)]
pub enum WardenDataError {
    /// Operating-system or socket I/O error.
    Io(io::Error),
    /// Shared-memory `rvisor-ring` transport error.
    Ring(RingError),
    /// Underlying wire decoding error.
    Wire(WireError),
    /// Caller supplied invalid request or lease arguments.
    InvalidRequest(String),
    /// Requested ring, queue, or object was not found on the daemon.
    NotFound(String),
    /// Peer failed daemon authorization checks.
    Unauthorized(String),
    /// Daemon has no upstream data relay backend configured.
    UpstreamUnavailable(String),
    /// The daemon sent a request that changes state upstream and its answer was lost: the data
    /// service may have applied it.
    UpstreamOutcomeUnknown(String),
    /// Daemon reported an internal error.
    RemoteInternal(String),
    /// Ring consumer cursor fell behind the ring's bounded retention window.
    RingLagged {
        requested_seq: u64,
        earliest_seq: u64,
        tail_seq: u64,
    },
    /// Queue is full.
    QueueFull,
    /// Queue delivery ID was unknown, already acked, or expired.
    DeliveryNotFound(u64),
    /// Distributed lease has reached or passed its safe local stop deadline.
    LeaseExpired {
        object_id: u64,
        resource: String,
        fencing_token: FencingToken,
    },
    /// Distributed lease was restored from a resume snapshot and must be re-verified with the
    /// server before resuming guest access.
    LeaseRequiresVerification {
        object_id: u64,
        resource: String,
        fencing_token: FencingToken,
    },
    /// Requested lease is not currently held by this warden.
    LeaseNotFound { object_id: u64, resource: String },
    /// Fencing token regression or mismatch when updating/renewing a lease.
    StaleFencingToken {
        object_id: u64,
        resource: String,
        expected: FencingToken,
        got: FencingToken,
    },
    /// Wire protocol version outside supported range.
    UnsupportedVersion { found: u16, min: u16, max: u16 },
    /// Framing or wire protocol violation.
    Protocol(String),
    /// Unknown or unrecognized error status code returned by `WorkerDataDaemon`.
    RemoteError { code: u16, message: String },
    /// Payload exceeds the ring's configured `max_msg_len`.
    MessageTooLarge { len: usize, max: usize },
    /// Snapshot encode/decode error.
    Snapshot(String),
    /// Underlying IPC channel closed.
    Closed,
    /// Blocking IPC operation timed out.
    TimedOut,
}

impl WardenDataError {
    /// Map a wire error status code and message returned by `WorkerDataDaemon` into its typed
    /// [`WardenDataError`] variant.
    pub fn from_remote(code: u16, message: String) -> Self {
        match code {
            STATUS_INVALID_REQUEST => Self::InvalidRequest(message),
            STATUS_NOT_FOUND => Self::NotFound(message),
            STATUS_QUEUE_FULL => Self::QueueFull,
            STATUS_DELIVERY_NOT_FOUND => {
                let id = parse_delivery_not_found_id(&message).unwrap_or(0);
                Self::DeliveryNotFound(id)
            }
            STATUS_UNSUPPORTED_VERSION => {
                let (found, min, max) = parse_unsupported_version(&message).unwrap_or((
                    0,
                    MIN_WORKER_DATA_PROTO_VERSION,
                    WORKER_DATA_PROTO_VERSION,
                ));
                Self::UnsupportedVersion { found, min, max }
            }
            STATUS_PROTOCOL => Self::Protocol(message),
            STATUS_UNAUTHORIZED => Self::Unauthorized(message),
            STATUS_UPSTREAM_UNAVAILABLE => Self::UpstreamUnavailable(message),
            STATUS_MESSAGE_TOO_LARGE => {
                let (len, max) = parse_message_too_large(&message).unwrap_or((0, 0));
                Self::MessageTooLarge { len, max }
            }
            STATUS_INTERNAL => Self::RemoteInternal(message),
            STATUS_OUTCOME_UNKNOWN => Self::UpstreamOutcomeUnknown(message),
            _ => Self::RemoteError { code, message },
        }
    }

    /// Returns `true` if this error indicates a broken or disconnected shared-memory transport
    /// (`Closed`, `TimedOut`, `Io`, or `Ring`), meaning the caller should tear down and reconnect
    /// its [`super::client::WardenDataClient`] rather than reusing the dead `RingPair`.
    pub fn is_transport_error(&self) -> bool {
        matches!(
            self,
            Self::Closed | Self::TimedOut | Self::Io(_) | Self::Ring(_)
        )
    }
}

fn parse_delivery_not_found_id(msg: &str) -> Option<u64> {
    let rest = msg.strip_prefix("delivery ")?;
    rest.split_whitespace().next()?.parse().ok()
}

fn parse_unsupported_version(msg: &str) -> Option<(u16, u16, u16)> {
    let rest = msg.strip_prefix("unsupported RVDR version ")?;
    let (found_str, tail) = rest.split_once(" (supported ")?;
    let range_str = tail.strip_suffix(')')?;
    let (min_str, max_str) = range_str.split_once("..=")?;
    Some((
        found_str.parse().ok()?,
        min_str.parse().ok()?,
        max_str.parse().ok()?,
    ))
}

fn parse_message_too_large(msg: &str) -> Option<(usize, usize)> {
    let rest = msg.strip_prefix("message length ")?;
    let (len_str, max_str) = rest.split_once(" exceeds max ")?;
    Some((len_str.parse().ok()?, max_str.parse().ok()?))
}

impl fmt::Display for WardenDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "warden-data I/O error: {err}"),
            Self::Ring(err) => write!(f, "warden-data ring error: {err}"),
            Self::Wire(err) => write!(f, "warden-data wire error: {err}"),
            Self::InvalidRequest(msg) => write!(f, "warden-data invalid request: {msg}"),
            Self::NotFound(msg) => write!(f, "warden-data object not found: {msg}"),
            Self::Unauthorized(msg) => write!(f, "warden-data unauthorized: {msg}"),
            Self::UpstreamUnavailable(msg) => {
                write!(f, "warden-data upstream relay unavailable: {msg}")
            }
            Self::UpstreamOutcomeUnknown(msg) => {
                write!(f, "warden-data upstream relay outcome unknown: {msg}")
            }
            Self::RemoteInternal(msg) => write!(f, "worker-data internal error: {msg}"),
            Self::RingLagged {
                requested_seq,
                earliest_seq,
                tail_seq,
            } => write!(
                f,
                "ring lagged: requested_seq={requested_seq} < earliest_seq={earliest_seq} (tail_seq={tail_seq})"
            ),
            Self::QueueFull => f.write_str("queue is full"),
            Self::DeliveryNotFound(id) => write!(f, "queue delivery {id} not found or expired"),
            Self::LeaseExpired {
                object_id,
                resource,
                fencing_token,
            } => write!(
                f,
                "lease expired for object={object_id} resource={resource:?} token={}",
                fencing_token.0
            ),
            Self::LeaseRequiresVerification {
                object_id,
                resource,
                fencing_token,
            } => write!(
                f,
                "lease requires server verification for object={object_id} resource={resource:?} token={}",
                fencing_token.0
            ),
            Self::LeaseNotFound {
                object_id,
                resource,
            } => write!(
                f,
                "lease not found for object={object_id} resource={resource:?}"
            ),
            Self::StaleFencingToken {
                object_id,
                resource,
                expected,
                got,
            } => write!(
                f,
                "stale fencing token for object={object_id} resource={resource:?}: expected {}, got {}",
                expected.0, got.0
            ),
            Self::UnsupportedVersion { found, min, max } => write!(
                f,
                "unsupported RVDR protocol version {found} (supported {min}..={max})"
            ),
            Self::Protocol(msg) => write!(f, "warden-data protocol error: {msg}"),
            Self::RemoteError { code, message } => {
                write!(f, "worker-data remote error (code {code}): {message}")
            }
            Self::MessageTooLarge { len, max } => {
                write!(f, "message length {len} exceeds maximum {max} bytes")
            }
            Self::Snapshot(msg) => write!(f, "data session snapshot error: {msg}"),
            Self::Closed => f.write_str("warden-data channel closed"),
            Self::TimedOut => f.write_str("warden-data operation timed out"),
        }
    }
}

impl std::error::Error for WardenDataError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Ring(err) => Some(err),
            Self::Wire(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for WardenDataError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<RingError> for WardenDataError {
    fn from(err: RingError) -> Self {
        match err {
            RingError::Closed => Self::Closed,
            RingError::TimedOut => Self::TimedOut,
            RingError::MessageTooLarge { len, max } => Self::MessageTooLarge { len, max },
            other => Self::Ring(other),
        }
    }
}

impl From<WireError> for WardenDataError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}
