//! Error types for `rvisor-warden-data`.

use std::fmt;
use std::io;

use rvisor_lease::{FencingToken, WireError};
use rvisor_ring::RingError;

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
    /// Error status returned by `WorkerDataDaemon`.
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
    /// Map a wire error status code and message returned by `WorkerDataDaemon`.
    pub fn from_remote(code: u16, message: String) -> Self {
        match code {
            3 => Self::QueueFull,
            _ => Self::RemoteError { code, message },
        }
    }
}

impl fmt::Display for WardenDataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "warden-data I/O error: {err}"),
            Self::Ring(err) => write!(f, "warden-data ring error: {err}"),
            Self::Wire(err) => write!(f, "warden-data wire error: {err}"),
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
