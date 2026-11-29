//! Error types for `rvisor-infra-autoscaler`.

use std::fmt;

/// Errors produced by the autoscaler, cloud drivers, drain orchestrator, and rollout controller.
#[derive(Debug)]
pub enum AutoscalerError {
    /// Invalid configuration or policy parameter.
    InvalidConfig(&'static str),
    /// Invalid input supplied to a controller operation.
    InvalidInput(String),
    /// Cloud provider operation failed.
    CloudDriver(String),
    /// HTTP/network transport failure talking to a cloud endpoint or IMDS.
    Transport(String),
    /// Failed to parse a cloud JSON payload, RFC 3339 timestamp, or wire buffer.
    Parse(String),
    /// Scale plugin execution or codec failure.
    Plugin(String),
    /// Worker drain or no-notice recovery failure.
    Drain(String),
    /// Rollout controller invariant violation or state error.
    Rollout(String),
    /// Underlying I/O error.
    Io(std::io::Error),
}

impl fmt::Display for AutoscalerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid autoscaler configuration: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::CloudDriver(msg) => write!(f, "cloud driver error: {msg}"),
            Self::Transport(msg) => write!(f, "transport error: {msg}"),
            Self::Parse(msg) => write!(f, "parse error: {msg}"),
            Self::Plugin(msg) => write!(f, "scale plugin error: {msg}"),
            Self::Drain(msg) => write!(f, "drain error: {msg}"),
            Self::Rollout(msg) => write!(f, "rollout error: {msg}"),
            Self::Io(err) => write!(f, "i/o error: {err}"),
        }
    }
}

impl std::error::Error for AutoscalerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for AutoscalerError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}
