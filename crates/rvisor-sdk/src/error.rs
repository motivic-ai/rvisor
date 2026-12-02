use std::fmt;
use std::io;

/// Convenient result alias for [`rvisor_sdk`](crate) operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by the rvisor Rust SDK.
#[derive(Debug)]
pub enum Error {
    /// Client configuration (URL, environment variables, options) is invalid.
    InvalidConfig(String),
    /// Caller supplied invalid input (e.g., malformed sandbox ID, digest, or command).
    InvalidInput(String),
    /// Network or I/O transport failure.
    Transport(io::Error),
    /// Operation exceeded its configured deadline (e.g., `wait_for_exit`).
    Timeout(String),
    /// Malformed HTTP framing, invalid JSON, or unexpected response payload.
    Protocol(String),
    /// Target resource was not found (`HTTP 404`).
    NotFound { path: String, message: String },
    /// Function revision conflict (`HTTP 409` with `error: "revision_conflict"`).
    RevisionConflict {
        path: String,
        message: String,
        next_revision: Option<u64>,
    },
    /// Endpoint is not implemented by the server (`HTTP 501`, e.g., M2/M3 routes on a G1 server).
    NotImplemented { path: String, message: String },
    /// Non-success HTTP status other than `404` or `501`.
    HttpStatus {
        status: u16,
        error: Option<String>,
        message: String,
        body: String,
    },
}

impl Error {
    /// Returns `true` if this error is an `HTTP 404 Not Found`.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound { .. })
    }

    /// Returns `true` if this error is an `HTTP 409 revision_conflict`.
    pub fn is_revision_conflict(&self) -> bool {
        matches!(self, Self::RevisionConflict { .. })
    }

    /// Returns `true` if this error is an `HTTP 501 Not Implemented`.
    pub fn is_not_implemented(&self) -> bool {
        matches!(self, Self::NotImplemented { .. })
    }

    /// Returns `true` if this error is a transport-layer failure.
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    /// Returns `true` if this error is a timeout.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }

    /// Returns the HTTP status code when this error originated from an HTTP response.
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::NotFound { .. } => Some(404),
            Self::RevisionConflict { .. } => Some(409),
            Self::NotImplemented { .. } => Some(501),
            Self::HttpStatus { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid configuration: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::Transport(err) => write!(f, "transport error: {err}"),
            Self::Timeout(msg) => write!(f, "timed out: {msg}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
            Self::NotFound { path, message } => {
                if message.is_empty() {
                    write!(f, "not found (404): {path}")
                } else {
                    write!(f, "not found (404) on {path}: {message}")
                }
            }
            Self::RevisionConflict { path, message, .. } => {
                if message.is_empty() {
                    write!(f, "revision conflict (409): {path}")
                } else {
                    write!(f, "revision conflict (409) on {path}: {message}")
                }
            }
            Self::NotImplemented { path, message } => {
                if message.is_empty() {
                    write!(f, "not implemented (501): {path}")
                } else {
                    write!(f, "not implemented (501) on {path}: {message}")
                }
            }
            Self::HttpStatus {
                status,
                error,
                message,
                ..
            } => match (error.as_deref(), message.as_str()) {
                (Some(code), msg) if !msg.is_empty() => {
                    write!(f, "HTTP {status} ({code}): {msg}")
                }
                (Some(code), _) => write!(f, "HTTP {status} ({code})"),
                (None, msg) if !msg.is_empty() => write!(f, "HTTP {status}: {msg}"),
                (None, _) => write!(f, "HTTP {status}"),
            },
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Transport(err)
    }
}
