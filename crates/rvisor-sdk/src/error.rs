use std::fmt;
use std::io;

use rvisor_protocol::JobId;

use crate::tunnels::{TunnelCurrent, TunnelGenerationCurrent};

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
    /// Tunnel exposure conflict (`HTTP 409` with `error: "tunnel_conflict"`).
    TunnelConflict {
        path: String,
        message: String,
        current: TunnelCurrent,
    },
    /// Tunnel rotation generation conflict (`HTTP 409` with `error: "tunnel_generation_conflict"`).
    TunnelGenerationConflict {
        path: String,
        message: String,
        current: TunnelGenerationCurrent,
    },
    /// Attempted to rotate a public (non-token-authenticated) tunnel
    /// (`HTTP 409` with `error: "tunnel_not_token_auth"`).
    TunnelNotTokenAuth { path: String, message: String },
    /// Tunnel no longer exists on its sandbox port or was replaced by another tunnel ID.
    TunnelGone {
        job_id: JobId,
        port: u16,
        tunnel_id: String,
        replaced_by: Option<String>,
        message: String,
    },
    /// Tunnel limit exceeded (`HTTP 409` with `error: "too_many_tunnels"`):
    /// either the per-sandbox limit (`MAX_TUNNELS_PER_SANDBOX = 16`) or the
    /// server-wide limit (16,384 active tunnels).
    TunnelLimit {
        path: String,
        status: u16,
        error: String,
        message: String,
    },
    /// Endpoint is not implemented by the server (`HTTP 501`, e.g., M2/M3 routes on a G1 server).
    NotImplemented { path: String, message: String },
    /// Command exceeded its exec timeout (`HTTP 408`, `error="exec_timeout"`).
    ExecTimeout {
        status: u16,
        code: Option<String>,
        message: String,
        timeout_ms: Option<u64>,
        body: String,
    },
    /// Sandbox is not running or not placed on the targeted worker (`HTTP 409`).
    SandboxNotRunning {
        status: u16,
        code: Option<String>,
        message: String,
        body: String,
    },
    /// Exec input or output exceeded the API or warden size limit (`HTTP 413`).
    ExecLimit {
        status: u16,
        code: Option<String>,
        message: String,
        body: String,
    },
    /// Guest could not start the exec command (`HTTP 422`, `error="exec_failed"`).
    ExecFailed {
        status: u16,
        code: Option<String>,
        message: String,
        body: String,
    },
    /// Worker or warden exec slots are temporarily saturated (`HTTP 503`, `error="exec_busy"`).
    ExecBusy {
        status: u16,
        code: Option<String>,
        message: String,
        retry_after_s: Option<u64>,
        body: String,
    },
    /// Non-success HTTP status not mapped to a more specific variant.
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

    /// Returns `true` if this error is an `HTTP 409 tunnel_conflict`.
    pub fn is_tunnel_conflict(&self) -> bool {
        matches!(self, Self::TunnelConflict { .. })
    }

    /// Returns `true` if this error is an `HTTP 409 tunnel_generation_conflict`.
    pub fn is_tunnel_generation_conflict(&self) -> bool {
        matches!(self, Self::TunnelGenerationConflict { .. })
    }

    /// Returns `true` if this error is an `HTTP 409 tunnel_not_token_auth`.
    pub fn is_tunnel_not_token_auth(&self) -> bool {
        matches!(self, Self::TunnelNotTokenAuth { .. })
    }

    /// Returns `true` if this error indicates a tunnel is gone or replaced.
    pub fn is_tunnel_gone(&self) -> bool {
        matches!(self, Self::TunnelGone { .. })
    }

    /// Returns `true` if this error indicates a tunnel limit (per-sandbox 16 or server-wide 16,384)
    /// was reached.
    pub fn is_tunnel_limit(&self) -> bool {
        matches!(self, Self::TunnelLimit { .. })
    }

    /// Returns `true` if this error is an `HTTP 501 Not Implemented`.
    pub fn is_not_implemented(&self) -> bool {
        matches!(self, Self::NotImplemented { .. })
    }

    /// Returns `true` if this error is a transport-layer failure.
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_))
    }

    /// Returns `true` if this error is a timeout (client-side wait or server-side `exec_timeout`).
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_) | Self::ExecTimeout { .. })
    }

    /// Returns `true` if the sandbox was not running or not placed when the call ran.
    pub fn is_sandbox_not_running(&self) -> bool {
        matches!(self, Self::SandboxNotRunning { .. })
    }

    /// Returns `true` if the error is an exec input/output limit (`HTTP 413`).
    pub fn is_exec_limit(&self) -> bool {
        matches!(self, Self::ExecLimit { .. })
    }

    /// Returns `true` if the guest could not start the exec command (`HTTP 422 exec_failed`).
    pub fn is_exec_failed(&self) -> bool {
        matches!(self, Self::ExecFailed { .. })
    }

    /// Returns `true` if the worker/warden reported `exec_busy` (`HTTP 503`).
    pub fn is_exec_busy(&self) -> bool {
        matches!(self, Self::ExecBusy { .. })
    }

    /// Returns the HTTP status code when this error originated from an HTTP response.
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::NotFound { .. } => Some(404),
            Self::RevisionConflict { .. }
            | Self::TunnelConflict { .. }
            | Self::TunnelGenerationConflict { .. }
            | Self::TunnelNotTokenAuth { .. } => Some(409),
            Self::TunnelLimit { status, .. } => Some(*status),
            Self::NotImplemented { .. } => Some(501),
            Self::ExecTimeout { status, .. }
            | Self::SandboxNotRunning { status, .. }
            | Self::ExecLimit { status, .. }
            | Self::ExecFailed { status, .. }
            | Self::ExecBusy { status, .. }
            | Self::HttpStatus { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Returns the structured API `error` code when present.
    pub fn error_code(&self) -> Option<&str> {
        match self {
            Self::ExecTimeout { code, .. }
            | Self::SandboxNotRunning { code, .. }
            | Self::ExecLimit { code, .. }
            | Self::ExecFailed { code, .. }
            | Self::ExecBusy { code, .. }
            | Self::HttpStatus { error: code, .. } => code.as_deref(),
            Self::RevisionConflict { .. } => Some("revision_conflict"),
            Self::TunnelConflict { .. } => Some("tunnel_conflict"),
            Self::TunnelGenerationConflict { .. } => Some("tunnel_generation_conflict"),
            Self::TunnelNotTokenAuth { .. } => Some("tunnel_not_token_auth"),
            Self::TunnelLimit { error, .. } => Some(error.as_str()),
            _ => None,
        }
    }

    /// Returns the echoed `timeout_ms` for [`Self::ExecTimeout`], if provided by the server.
    pub fn timeout_ms(&self) -> Option<u64> {
        match self {
            Self::ExecTimeout { timeout_ms, .. } => *timeout_ms,
            _ => None,
        }
    }

    /// Returns the `Retry-After` delay in seconds for [`Self::ExecBusy`], if the server sent a
    /// non-negative integer value.
    pub fn retry_after_s(&self) -> Option<u64> {
        match self {
            Self::ExecBusy { retry_after_s, .. } => *retry_after_s,
            _ => None,
        }
    }
}

fn write_http_error(
    f: &mut fmt::Formatter<'_>,
    status: u16,
    code: Option<&str>,
    message: &str,
) -> fmt::Result {
    match (code, message) {
        (Some(c), msg) if !msg.is_empty() => write!(f, "HTTP {status} ({c}): {msg}"),
        (Some(c), _) => write!(f, "HTTP {status} ({c})"),
        (None, msg) if !msg.is_empty() => write!(f, "HTTP {status}: {msg}"),
        (None, _) => write!(f, "HTTP {status}"),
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
            Self::TunnelConflict {
                path,
                message,
                current,
            } => {
                if message.is_empty() {
                    write!(
                        f,
                        "tunnel conflict (409) on {path} (current: tunnel_id={}, auth={})",
                        current.tunnel_id, current.auth
                    )
                } else {
                    write!(
                        f,
                        "tunnel conflict (409) on {path}: {message} (current: tunnel_id={}, auth={})",
                        current.tunnel_id, current.auth
                    )
                }
            }
            Self::TunnelGenerationConflict {
                path,
                message,
                current,
            } => {
                if message.is_empty() {
                    write!(
                        f,
                        "tunnel generation conflict (409) on {path} (current: tunnel_id={}, generation={})",
                        current.tunnel_id, current.generation
                    )
                } else {
                    write!(
                        f,
                        "tunnel generation conflict (409) on {path}: {message} (current: tunnel_id={}, generation={})",
                        current.tunnel_id, current.generation
                    )
                }
            }
            Self::TunnelNotTokenAuth { path, message } => {
                if message.is_empty() {
                    write!(f, "tunnel is not token-authenticated (409) on {path}")
                } else {
                    write!(
                        f,
                        "tunnel is not token-authenticated (409) on {path}: {message}"
                    )
                }
            }
            Self::TunnelGone {
                job_id,
                port,
                tunnel_id,
                message,
                ..
            } => {
                if message.is_empty() {
                    write!(f, "tunnel gone ({tunnel_id} on {job_id}:{port})")
                } else {
                    write!(f, "tunnel gone: {message}")
                }
            }
            Self::TunnelLimit {
                path,
                status,
                error,
                message,
            } => {
                if message.is_empty() {
                    write!(f, "tunnel limit exceeded ({status} {error}) on {path}")
                } else {
                    write!(
                        f,
                        "tunnel limit exceeded ({status} {error}) on {path}: {message}"
                    )
                }
            }
            Self::NotImplemented { path, message } => {
                if message.is_empty() {
                    write!(f, "not implemented (501): {path}")
                } else {
                    write!(f, "not implemented (501) on {path}: {message}")
                }
            }
            Self::ExecTimeout {
                status,
                code,
                message,
                timeout_ms,
                ..
            } => {
                write_http_error(f, *status, code.as_deref(), message)?;
                if let Some(ms) = timeout_ms {
                    write!(f, " (timeout_ms={ms})")?;
                }
                Ok(())
            }
            Self::SandboxNotRunning {
                status,
                code,
                message,
                ..
            }
            | Self::ExecLimit {
                status,
                code,
                message,
                ..
            }
            | Self::ExecFailed {
                status,
                code,
                message,
                ..
            }
            | Self::HttpStatus {
                status,
                error: code,
                message,
                ..
            } => write_http_error(f, *status, code.as_deref(), message),
            Self::ExecBusy {
                status,
                code,
                message,
                retry_after_s,
                ..
            } => {
                write_http_error(f, *status, code.as_deref(), message)?;
                if let Some(secs) = retry_after_s {
                    write!(f, " (retry_after_s={secs})")?;
                }
                Ok(())
            }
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
