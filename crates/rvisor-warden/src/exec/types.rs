//! Public types for managed guest exec sessions, output slices, and live streams.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_protocol::{MAX_EXEC_OUTPUT_BYTES, RuntimeExec};

/// Minimum per-stream retained output ring buffer size (4 KiB).
pub const MIN_OUTPUT_BUFFER_BYTES: usize = 4 * 1024;

/// Maximum per-stream retained output ring buffer size (16 MiB).
pub const MAX_OUTPUT_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// Opaque identifier for a managed guest exec session.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ExecId(u64);

impl ExecId {
    /// Construct an [`ExecId`] from its raw numeric value.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Return the raw numeric identifier.
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ExecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "exec-{:016x}", self.0)
    }
}

impl FromStr for ExecId {
    type Err = ExecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let Some(hex) = s.strip_prefix("exec-") else {
            return Err(ExecError::InvalidArgument(format!(
                "invalid exec id {s:?}: missing 'exec-' prefix"
            )));
        };
        if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ExecError::InvalidArgument(format!(
                "invalid exec id {s:?}: expected 1..=16 hex digits"
            )));
        }
        let raw = u64::from_str_radix(hex, 16)
            .map_err(|_| ExecError::InvalidArgument(format!("invalid exec id {s:?}")))?;
        Ok(Self(raw))
    }
}

/// Options controlling how a managed exec session runs and retains output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecStartOptions {
    /// Per-stream retained ring buffer capacity in bytes.
    ///
    /// Clamped to `MIN_OUTPUT_BUFFER_BYTES..=MAX_OUTPUT_BUFFER_BYTES` (`4 KiB..=16 MiB`).
    /// Defaults to [`MAX_EXEC_OUTPUT_BYTES`].
    pub max_output_buffer_bytes: usize,
    /// When `true` and [`Self::timeout`] is `None`, the exec runs without a wall-clock
    /// timeout until the guest process exits, is explicitly killed, or the sandbox exits.
    pub detached: bool,
    /// Optional explicit wall-clock timeout overriding `req.timeout_ms`.
    ///
    /// - `Some(d)`: enforces timeout `d`.
    /// - `None` with `detached == true`: no timeout.
    /// - `None` with `detached == false`: uses `Duration::from_millis(req.timeout_ms)`.
    pub timeout: Option<Duration>,
}

impl Default for ExecStartOptions {
    fn default() -> Self {
        Self {
            max_output_buffer_bytes: MAX_EXEC_OUTPUT_BYTES,
            detached: false,
            timeout: None,
        }
    }
}

impl ExecStartOptions {
    /// Detached background exec with no wall-clock timeout and default ring capacity.
    pub fn detached() -> Self {
        Self {
            detached: true,
            timeout: None,
            ..Self::default()
        }
    }

    /// Exec with an explicit wall-clock timeout overriding `req.timeout_ms`.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout: Some(timeout),
            ..Self::default()
        }
    }

    /// Return the per-stream output ring capacity clamped to valid bounds.
    pub fn clamped_buffer_bytes(&self) -> usize {
        self.max_output_buffer_bytes
            .clamp(MIN_OUTPUT_BUFFER_BYTES, MAX_OUTPUT_BUFFER_BYTES)
    }

    /// Resolve the effective wall-clock timeout for `req`.
    pub fn effective_timeout(&self, req: &RuntimeExec) -> Option<Duration> {
        if self.timeout.is_some() {
            self.timeout
        } else if self.detached {
            None
        } else {
            Some(Duration::from_millis(req.timeout_ms))
        }
    }
}

/// Which standard output stream a chunk or truncation event belongs to.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExecOutputStream {
    Stdout,
    Stderr,
}

/// A single contiguous output chunk with its monotonic stream byte offset.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecOutputChunk {
    pub stream: ExecOutputStream,
    pub offset: u64,
    pub data: Vec<u8>,
}

/// Lifecycle state of a managed guest exec session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecState {
    Running { pid: u32 },
    Exited { exit_code: i32, signal: Option<i32> },
    Failed { code: i32, message: String },
}

impl ExecState {
    /// Return `true` once the process has reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Running { .. })
    }
}

/// Point-in-time status snapshot of a managed guest exec session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecStatus {
    pub id: ExecId,
    pub state: ExecState,
    /// Total monotonic bytes produced on stdout.
    pub stdout_bytes: u64,
    /// Total monotonic bytes produced on stderr.
    pub stderr_bytes: u64,
    /// Earliest available byte offset still retained in the stdout ring.
    pub stdout_dropped_bytes: u64,
    /// Earliest available byte offset still retained in the stderr ring.
    pub stderr_dropped_bytes: u64,
}

/// Incremental slice of retained stdout/stderr output from a managed exec session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecOutputSlice {
    pub stdout: Vec<u8>,
    /// Actual starting byte offset of [`Self::stdout`] (may exceed the requested
    /// offset if the output ring evicted older bytes).
    pub stdout_offset: u64,
    /// Next byte offset to request for subsequent stdout reads.
    pub stdout_next_offset: u64,
    pub stderr: Vec<u8>,
    /// Actual starting byte offset of [`Self::stderr`] (may exceed the requested
    /// offset if the output ring evicted older bytes).
    pub stderr_offset: u64,
    /// Next byte offset to request for subsequent stderr reads.
    pub stderr_next_offset: u64,
    /// `true` once the process has exited/failed AND all pipe bytes have been drained.
    pub done: bool,
}

/// Event delivered over an [`crate::exec::ExecStreamReceiver`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecStreamEvent {
    Chunk {
        stream: ExecOutputStream,
        offset: u64,
        data: Vec<u8>,
    },
    /// Emitted when a subscriber's requested offset was already evicted from the
    /// output ring, or when a slow subscriber lagged behind live output.
    Truncated {
        stream: ExecOutputStream,
        dropped_until: u64,
    },
    Exited {
        exit_code: i32,
        signal: Option<i32>,
    },
    Failed {
        code: i32,
        message: String,
    },
}

/// Errors returned by [`crate::exec::ExecManager`] and [`crate::exec::ExecHandle`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecError {
    NotFound(ExecId),
    InvalidArgument(String),
    TooManyActive,
    SandboxExited,
    Busy,
    TimedOut,
    Errno(Errno),
}

impl ExecError {
    /// Convert a low-level guest launch/control [`Errno`] into an [`ExecError`].
    pub(crate) fn from_errno(errno: Errno) -> Self {
        match errno {
            Errno::ESRCH => Self::SandboxExited,
            Errno::EBUSY => Self::Busy,
            Errno::ETIMEDOUT => Self::TimedOut,
            other => Self::Errno(other),
        }
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "exec session {id} not found"),
            Self::InvalidArgument(msg) => write!(f, "invalid exec argument: {msg}"),
            Self::TooManyActive => write!(f, "too many active exec sessions"),
            Self::SandboxExited => write!(f, "sandbox has exited"),
            Self::Busy => write!(f, "sandbox is busy"),
            Self::TimedOut => write!(f, "exec wait timed out"),
            Self::Errno(errno) => write!(
                f,
                "sandbox exec: {}",
                std::io::Error::from_raw_os_error(errno.raw())
            ),
        }
    }
}

impl std::error::Error for ExecError {}
