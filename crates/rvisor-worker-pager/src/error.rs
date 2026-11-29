//! Error types and wire error codes for `rvisor-worker-pager`.

use std::fmt;
use std::io;

use rvisor_blob::BlobError;
use rvisor_ring::RingError;

/// Compact wire error code exchanged in [`crate::proto::PagerResponse::Error`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u16)]
pub enum ErrorCode {
    InvalidRequest = 1,
    UnsupportedVersion = 2,
    NotFound = 3,
    Unauthorized = 4,
    ExternalContentChanged = 5,
    VerificationFailed = 6,
    OutOfBounds = 7,
    Io = 8,
    Internal = 9,
    QuotaExceeded = 10,
}

impl ErrorCode {
    /// Decode an [`ErrorCode`] from its little-endian `u16` wire discriminant.
    pub const fn from_u16(v: u16) -> Option<Self> {
        match v {
            1 => Some(Self::InvalidRequest),
            2 => Some(Self::UnsupportedVersion),
            3 => Some(Self::NotFound),
            4 => Some(Self::Unauthorized),
            5 => Some(Self::ExternalContentChanged),
            6 => Some(Self::VerificationFailed),
            7 => Some(Self::OutOfBounds),
            8 => Some(Self::Io),
            9 => Some(Self::Internal),
            10 => Some(Self::QuotaExceeded),
            _ => None,
        }
    }
}

/// Errors returned by `rvisor-worker-pager` daemon, cache, upload, relay, and client APIs.
#[derive(Debug)]
pub enum PagerError {
    /// Underlying filesystem or OS I/O error.
    Io(io::Error),
    /// Blob hashing, framing, store, or external-bucket error.
    Blob(BlobError),
    /// Shared-memory ring or `SCM_RIGHTS` IPC error.
    Ring(RingError),
    /// Wire framing or IPC protocol violation.
    Protocol(String),
    /// Negotiated or per-frame protocol version is outside the supported window.
    UnsupportedVersion { found: u16, min: u16, max: u16 },
    /// Invalid daemon, cache, or CLI configuration.
    InvalidConfig(String),
    /// Malformed or disallowed request argument.
    InvalidRequest(String),
    /// Requested blob, external object, or peer transfer key was not found.
    NotFound(String),
    /// Sandbox lacks worker-registered authorization for the requested resource.
    Unauthorized(String),
    /// Pinned external bucket object changed or disappeared mid-read (never returns torn data).
    ExternalContentChanged(String),
    /// Cryptographic manifest or leaf digest verification failed.
    VerificationFailed(String),
    /// Requested byte range exceeded the object's bounds or overflowed.
    OutOfBounds { offset: u64, len: u64, total: u64 },
    /// The resolve would take the job past `max_job_bytes` of cache files handed to it.
    QuotaExceeded(String),
    /// IPC peer or daemon closed the session.
    Closed,
    /// Structured error returned by the remote pager daemon.
    Remote { code: ErrorCode, message: String },
}

impl PagerError {
    /// Map this error to a wire [`ErrorCode`] and human-readable message for IPC error responses.
    pub fn to_wire(&self) -> (ErrorCode, String) {
        match self {
            Self::UnsupportedVersion { .. } => (ErrorCode::UnsupportedVersion, self.to_string()),
            Self::InvalidRequest(_) | Self::InvalidConfig(_) | Self::Protocol(_) => {
                (ErrorCode::InvalidRequest, self.to_string())
            }
            Self::NotFound(_) => (ErrorCode::NotFound, self.to_string()),
            Self::Unauthorized(_) => (ErrorCode::Unauthorized, self.to_string()),
            Self::ExternalContentChanged(_) => {
                (ErrorCode::ExternalContentChanged, self.to_string())
            }
            Self::VerificationFailed(_) => (ErrorCode::VerificationFailed, self.to_string()),
            Self::OutOfBounds { .. } => (ErrorCode::OutOfBounds, self.to_string()),
            Self::QuotaExceeded(_) => (ErrorCode::QuotaExceeded, self.to_string()),
            Self::Io(_) => (ErrorCode::Io, self.to_string()),
            Self::Closed => (ErrorCode::Io, self.to_string()),
            Self::Remote { code, message } => (*code, message.clone()),
            Self::Ring(err) => match err {
                RingError::InvalidRange { .. } | RingError::Truncated { .. } => {
                    (ErrorCode::InvalidRequest, err.to_string())
                }
                RingError::UnsupportedVersion { .. } => {
                    (ErrorCode::UnsupportedVersion, err.to_string())
                }
                RingError::Io(_) | RingError::Closed | RingError::TimedOut => {
                    (ErrorCode::Io, err.to_string())
                }
                _ => (ErrorCode::InvalidRequest, err.to_string()),
            },
            Self::Blob(err) => match err {
                BlobError::NotFound(_) | BlobError::ExternalNotFound { .. } => {
                    (ErrorCode::NotFound, err.to_string())
                }
                BlobError::Unauthorized(_) => (ErrorCode::Unauthorized, err.to_string()),
                BlobError::ExternalContentChanged { .. } => {
                    (ErrorCode::ExternalContentChanged, err.to_string())
                }
                BlobError::DigestMismatch { .. }
                | BlobError::BlobIdMismatch { .. }
                | BlobError::LengthMismatch { .. } => {
                    (ErrorCode::VerificationFailed, err.to_string())
                }
                BlobError::OutOfBounds { .. } => (ErrorCode::OutOfBounds, err.to_string()),
                BlobError::Io(_) | BlobError::HttpStatus { .. } => (ErrorCode::Io, err.to_string()),
                _ => (ErrorCode::InvalidRequest, err.to_string()),
            },
        }
    }

    /// Reconstruct a client-side [`PagerError`] from a remote wire [`ErrorCode`] and message.
    pub fn from_wire(code: ErrorCode, message: String) -> Self {
        match code {
            ErrorCode::InvalidRequest => Self::InvalidRequest(message),
            ErrorCode::UnsupportedVersion => Self::Remote { code, message },
            ErrorCode::NotFound => Self::NotFound(message),
            ErrorCode::Unauthorized => Self::Unauthorized(message),
            ErrorCode::ExternalContentChanged => Self::ExternalContentChanged(message),
            ErrorCode::VerificationFailed => Self::VerificationFailed(message),
            ErrorCode::OutOfBounds => Self::Remote { code, message },
            ErrorCode::QuotaExceeded => Self::QuotaExceeded(message),
            ErrorCode::Io | ErrorCode::Internal => Self::Remote { code, message },
        }
    }

    /// Returns `true` if this error indicates a closed IPC channel or disconnected peer.
    pub const fn is_closed(&self) -> bool {
        matches!(self, Self::Closed | Self::Ring(RingError::Closed))
    }
}

impl fmt::Display for PagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "pager I/O error: {err}"),
            Self::Blob(err) => write!(f, "pager blob error: {err}"),
            Self::Ring(err) => write!(f, "pager ring IPC error: {err}"),
            Self::Protocol(msg) => write!(f, "pager protocol error: {msg}"),
            Self::UnsupportedVersion { found, min, max } => write!(
                f,
                "unsupported pager protocol version {found} (supported range: {min}..={max})"
            ),
            Self::InvalidConfig(msg) => write!(f, "invalid pager configuration: {msg}"),
            Self::InvalidRequest(msg) => write!(f, "invalid pager request: {msg}"),
            Self::NotFound(msg) => write!(f, "pager resource not found: {msg}"),
            Self::Unauthorized(msg) => write!(f, "pager unauthorized: {msg}"),
            Self::ExternalContentChanged(msg) => {
                write!(f, "external content changed: {msg}")
            }
            Self::VerificationFailed(msg) => write!(f, "blob verification failed: {msg}"),
            Self::OutOfBounds { offset, len, total } => write!(
                f,
                "range out of bounds: offset {offset} + len {len} exceeds total {total}"
            ),
            Self::QuotaExceeded(msg) => write!(f, "pager job quota exceeded: {msg}"),
            Self::Closed => f.write_str("pager IPC connection closed"),
            Self::Remote { code, message } => write!(f, "remote pager error ({code:?}): {message}"),
        }
    }
}

impl std::error::Error for PagerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Blob(err) => Some(err),
            Self::Ring(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for PagerError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<BlobError> for PagerError {
    fn from(err: BlobError) -> Self {
        match err {
            BlobError::Unauthorized(msg) => Self::Unauthorized(msg),
            BlobError::ExternalContentChanged {
                bucket,
                key,
                expected_pin,
            } => Self::ExternalContentChanged(format!(
                "s3://{bucket}/{key} changed from pinned {expected_pin}"
            )),
            BlobError::DigestMismatch { .. } | BlobError::BlobIdMismatch { .. } => {
                Self::VerificationFailed(err.to_string())
            }
            BlobError::OutOfBounds { offset, len, total } => {
                Self::OutOfBounds { offset, len, total }
            }
            other => Self::Blob(other),
        }
    }
}

impl From<RingError> for PagerError {
    fn from(err: RingError) -> Self {
        match err {
            RingError::Closed => Self::Closed,
            other => Self::Ring(other),
        }
    }
}
