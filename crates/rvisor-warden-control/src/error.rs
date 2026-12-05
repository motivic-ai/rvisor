//! Error types and stable protocol error codes for `rvisor-warden-control`.

use std::fmt;
use std::io;

use rvisor_protocol::{FrameHeader, RuntimeStatus, WireError};

/// Stable error codes returned in [`rvisor_protocol::RuntimeControlMessage::Error`].
pub mod error_codes {
    /// Wire frame magic, version, length, or payload encoding was invalid.
    pub const MALFORMED_FRAME: i32 = -1;
    /// Frame payload length exceeded the server's configured maximum bound.
    pub const PAYLOAD_TOO_LARGE: i32 = -2;
    /// Message variant is not valid from a client (e.g., `Ready`, `Status`, `Exited`, `Error`).
    pub const UNEXPECTED_MESSAGE: i32 = -3;
    /// Operation is invalid in the current warden lifecycle state.
    pub const INVALID_STATE: i32 = -4;
    /// Frame read timed out mid-frame before all bytes arrived.
    pub const READ_TIMEOUT: i32 = -5;
    /// Server rejected the connection because the concurrent client limit was reached.
    pub const TOO_MANY_CLIENTS: i32 = -6;
    /// The runtime command queue is full. The client may retry later.
    pub const COMMAND_QUEUE_FULL: i32 = -7;
    /// Failed to open the blob store or load/verify a required blob.
    pub const BLOB_LOAD_FAILED: i32 = -10;
    /// Failed to resolve an executable ELF from a `ColdBootSpec` or `RVIM` image index.
    pub const IMAGE_RESOLVE_FAILED: i32 = -11;
    /// No native guest execution platform backend exists for this host OS/architecture.
    pub const UNSUPPORTED_PLATFORM: i32 = -12;
    /// Failed to parse or map the guest static ELF64 binary into the guest address space.
    pub const ELF_LOAD_FAILED: i32 = -13;
    /// Failed to initialize kernel tables, address space, vCPU, or host resources.
    pub const RUNTIME_INIT_FAILED: i32 = -14;
    /// Internal runtime or thread-spawning failure.
    pub const INTERNAL_ERROR: i32 = -15;
    /// Live snapshot capture or restore failure (`rvisor-warden-snapshot`).
    pub const SNAPSHOT_FAILED: i32 = -16;
    /// The GPUs given to a start from a manifest do not match the snapshot's.
    pub const GPU_HARDWARE_MISMATCH: i32 = -17;
    /// Snapshot refused because an active CUDA context is open while GPU capture
    /// was not requested (`gpu=False`); API maps this code to HTTP `409 Conflict`.
    pub const ACTIVE_CUDA_CONTEXT: i32 = -18;
    /// Operation not supported (`-EOPNOTSUPP`).
    pub const EOPNOTSUPP: i32 = -95;
}

/// Errors produced when reading a framed [`rvisor_protocol::RuntimeControlMessage`] from a stream.
#[derive(Debug)]
pub enum FrameError {
    /// Frame header magic or protocol version was invalid (stream framing is lost).
    InvalidHeader {
        /// Preserved correlation ID when the frame magic matched; otherwise `0`.
        correlation_id: u64,
        source: WireError,
    },
    /// Frame declared a payload larger than the configured maximum bound (stream framing is lost).
    PayloadTooLarge {
        correlation_id: u64,
        payload_len: u32,
        max_payload_len: usize,
    },
    /// Stream reached EOF partway through a frame header or payload (stream framing is lost).
    Truncated {
        correlation_id: Option<u64>,
        expected: usize,
        actual: usize,
    },
    /// Stream timed out after receiving part of a frame (stream framing is lost).
    ReadTimeout { correlation_id: Option<u64> },
    /// Frame boundaries were valid and fully consumed, but payload decoding failed.
    InvalidPayload {
        header: FrameHeader,
        source: WireError,
    },
    /// Underlying transport I/O error.
    Io(io::Error),
}

impl FrameError {
    /// Returns `true` if stream framing is still synchronized and further frames may be read.
    pub const fn framing_intact(&self) -> bool {
        matches!(self, Self::InvalidPayload { .. })
    }

    /// Returns the best-effort correlation ID associated with this error, or `0` if unavailable.
    pub const fn correlation_id(&self) -> u64 {
        match self {
            Self::InvalidHeader { correlation_id, .. }
            | Self::PayloadTooLarge { correlation_id, .. } => *correlation_id,
            Self::Truncated { correlation_id, .. } | Self::ReadTimeout { correlation_id } => {
                match *correlation_id {
                    Some(id) => id,
                    None => 0,
                }
            }
            Self::InvalidPayload { header, .. } => header.correlation_id,
            Self::Io(_) => 0,
        }
    }

    /// Returns the protocol error code for [`rvisor_protocol::RuntimeControlMessage::Error`].
    pub const fn protocol_code(&self) -> i32 {
        match self {
            Self::PayloadTooLarge { .. } => error_codes::PAYLOAD_TOO_LARGE,
            Self::ReadTimeout { .. } => error_codes::READ_TIMEOUT,
            Self::InvalidHeader { .. }
            | Self::Truncated { .. }
            | Self::InvalidPayload { .. }
            | Self::Io(_) => error_codes::MALFORMED_FRAME,
        }
    }
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHeader { source, .. } => write!(f, "invalid frame header: {source}"),
            Self::PayloadTooLarge {
                payload_len,
                max_payload_len,
                ..
            } => write!(
                f,
                "frame payload length {payload_len} exceeds maximum {max_payload_len}"
            ),
            Self::Truncated {
                expected, actual, ..
            } => write!(
                f,
                "truncated frame: expected {expected} bytes, got {actual}"
            ),
            Self::ReadTimeout { .. } => write!(f, "timed out reading partial frame"),
            Self::InvalidPayload { source, .. } => write!(f, "invalid frame payload: {source}"),
            Self::Io(err) => write!(f, "frame I/O error: {err}"),
        }
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidHeader { source, .. } | Self::InvalidPayload { source, .. } => {
                Some(source)
            }
            Self::Io(err) => Some(err),
            Self::PayloadTooLarge { .. } | Self::Truncated { .. } | Self::ReadTimeout { .. } => {
                None
            }
        }
    }
}

/// Errors returned by [`crate::WardenControlServer`], [`crate::ExitJournal`], and framing helpers.
#[derive(Debug)]
pub enum ControlError {
    /// Underlying filesystem or socket I/O error.
    Io(io::Error),
    /// Wire encoding or decoding error.
    Wire(WireError),
    /// Frame-level read error.
    Frame(FrameError),
    /// Invalid server configuration or invalid filesystem path.
    InvalidArgument(&'static str),
    /// Lifecycle transition was not valid in the current warden state.
    InvalidState {
        expected: &'static str,
        actual: RuntimeStatus,
    },
    /// Operation or snapshot requires a newer warden binary build than the running build.
    IncompatibleBuild {
        minimum_build: u64,
        current_build: u64,
    },
    /// Control server has been shut down.
    Shutdown,
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "control I/O error: {err}"),
            Self::Wire(err) => write!(f, "control wire error: {err}"),
            Self::Frame(err) => write!(f, "control frame error: {err}"),
            Self::InvalidArgument(msg) => write!(f, "invalid control argument: {msg}"),
            Self::InvalidState { expected, actual } => {
                write!(
                    f,
                    "invalid warden control state: expected {expected}, actual {actual:?}"
                )
            }
            Self::IncompatibleBuild {
                minimum_build,
                current_build,
            } => write!(
                f,
                "incompatible warden build: requires at least v{minimum_build}, running v{current_build}"
            ),
            Self::Shutdown => write!(f, "warden control server has shut down"),
        }
    }
}

impl std::error::Error for ControlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Wire(err) => Some(err),
            Self::Frame(err) => Some(err),
            Self::InvalidArgument(_)
            | Self::InvalidState { .. }
            | Self::IncompatibleBuild { .. }
            | Self::Shutdown => None,
        }
    }
}

impl From<io::Error> for ControlError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WireError> for ControlError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl From<FrameError> for ControlError {
    fn from(err: FrameError) -> Self {
        Self::Frame(err)
    }
}
