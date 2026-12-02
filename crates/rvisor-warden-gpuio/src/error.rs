//! Error types and wire status codes for `rvisor-warden-gpuio`.

use std::fmt;
use std::io;

/// Convenience result alias for broker operations.
pub type Result<T> = std::result::Result<T, BrokerError>;

/// Fixed little-endian status code carried on the wire and in SHM ring completions.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum BrokerErrorCode {
    /// Operation succeeded.
    Ok = 0,
    /// Host OS syscall failed; accompanied by raw `errno`.
    OsError = 1,
    /// Operation rejected because this connection is in `Standby` role before `CommitActive`.
    StandbyRestricted = 2,
    /// Operation rejected because this connection is no longer the `Active` warden (e.g., demoted).
    NotActive = 3,
    /// Unknown or closed [`crate::BrokerFd`].
    InvalidFd = 4,
    /// Ioctl parameter block exceeds the configured maximum (default 1 MiB).
    ParamTooLarge = 5,
    /// Arena offset + length exceeds the shared parameter arena bounds.
    ArenaOutOfBounds = 6,
    /// Device path is outside the broker's allowed prefixes or failed path validation.
    PathNotAllowed = 7,
    /// Peer presented a protocol version other than [`crate::PROTOCOL_VERSION`].
    UnsupportedVersion = 8,
    /// Wire framing or message decoding error.
    ProtocolError = 9,
    /// Another standby warden is already attached.
    StandbyAlreadyAttached = 10,
    /// `CommitActive` attempted by a connection that is not in `Standby` role.
    NotStandby = 11,
    /// `AttachActive` attempted while an active warden is already attached.
    AlreadyActive = 12,
    /// Invalid request arguments (unaligned offset, unsupported flags, missing FD, etc.).
    InvalidArgument = 13,
    /// Ioctl capacity is busy, or active attach is blocked by a pending commit or fenced ioctls.
    Busy = 14,
    /// Unknown transient mapping ID.
    MappingNotFound = 15,
    /// Client could not map the shared arena at the broker's exact virtual address.
    ArenaAddressMismatch = 16,
    /// Connection closed or broker shutting down.
    Closed = 17,
    /// Unexpected internal broker error.
    Internal = 18,
    /// Running ioctls of the fenced epoch exceeded the commit deadline.
    CommitDrainTimeout = 19,
}

impl BrokerErrorCode {
    /// Converts a raw `u32` wire code into [`BrokerErrorCode`].
    pub const fn from_u32(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Ok),
            1 => Some(Self::OsError),
            2 => Some(Self::StandbyRestricted),
            3 => Some(Self::NotActive),
            4 => Some(Self::InvalidFd),
            5 => Some(Self::ParamTooLarge),
            6 => Some(Self::ArenaOutOfBounds),
            7 => Some(Self::PathNotAllowed),
            8 => Some(Self::UnsupportedVersion),
            9 => Some(Self::ProtocolError),
            10 => Some(Self::StandbyAlreadyAttached),
            11 => Some(Self::NotStandby),
            12 => Some(Self::AlreadyActive),
            13 => Some(Self::InvalidArgument),
            14 => Some(Self::Busy),
            15 => Some(Self::MappingNotFound),
            16 => Some(Self::ArenaAddressMismatch),
            17 => Some(Self::Closed),
            18 => Some(Self::Internal),
            19 => Some(Self::CommitDrainTimeout),
            _ => None,
        }
    }
}

/// Errors returned by `rvisor-warden-gpuio` server, client, arena, and protocol APIs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BrokerError {
    /// Host OS error carrying the raw Linux `errno`.
    Os { errno: i32, detail: String },
    /// Standby warden attempted a mutating operation before `CommitActive`.
    StandbyRestricted,
    /// Demoted or non-active warden attempted a mutating operation.
    NotActive,
    /// Unknown or already-closed broker descriptor handle.
    InvalidFd(u32),
    /// Ioctl parameter block exceeded the broker's maximum allowed length.
    ParamTooLarge { len: u32, max: u32 },
    /// Arena range `[offset, offset + len)` is out of bounds for `arena_size`.
    ArenaOutOfBounds {
        offset: u64,
        len: u64,
        arena_size: u64,
    },
    /// Device path is disallowed by the broker's prefix policy or contains invalid components.
    PathNotAllowed(String),
    /// Peer presented a protocol version other than [`crate::PROTOCOL_VERSION`].
    UnsupportedVersion { found: u16, expected: u16 },
    /// Wire framing or codec error.
    Protocol(String),
    /// A standby warden is already attached to this broker.
    StandbyAlreadyAttached,
    /// Only an attached standby warden may call `CommitActive`.
    NotStandby,
    /// An active warden is already attached; attach as standby instead.
    AlreadyActive,
    /// Invalid argument passed to a broker operation.
    InvalidArgument(String),
    /// An arena range, ring slot or queue entry is unavailable, or active attach must wait
    /// for a pending standby commit or for ioctls of the fenced epoch.
    Busy,
    /// Transient mapping handle does not exist.
    MappingNotFound(u64),
    /// Shared parameter arena could not be mapped at the required fixed virtual address.
    ArenaAddressMismatch { expected: u64, detail: String },
    /// Broker connection closed or broker is shutting down.
    Closed,
    /// Internal broker error.
    Internal(String),
    /// Running ioctls of the fenced epoch exceeded the commit deadline.
    CommitDrainTimeout,
}

impl BrokerError {
    /// Returns the wire [`BrokerErrorCode`] corresponding to this error.
    pub const fn code(&self) -> BrokerErrorCode {
        match self {
            Self::Os { .. } => BrokerErrorCode::OsError,
            Self::StandbyRestricted => BrokerErrorCode::StandbyRestricted,
            Self::NotActive => BrokerErrorCode::NotActive,
            Self::InvalidFd(_) => BrokerErrorCode::InvalidFd,
            Self::ParamTooLarge { .. } => BrokerErrorCode::ParamTooLarge,
            Self::ArenaOutOfBounds { .. } => BrokerErrorCode::ArenaOutOfBounds,
            Self::PathNotAllowed(_) => BrokerErrorCode::PathNotAllowed,
            Self::UnsupportedVersion { .. } => BrokerErrorCode::UnsupportedVersion,
            Self::Protocol(_) => BrokerErrorCode::ProtocolError,
            Self::StandbyAlreadyAttached => BrokerErrorCode::StandbyAlreadyAttached,
            Self::NotStandby => BrokerErrorCode::NotStandby,
            Self::AlreadyActive => BrokerErrorCode::AlreadyActive,
            Self::InvalidArgument(_) => BrokerErrorCode::InvalidArgument,
            Self::Busy => BrokerErrorCode::Busy,
            Self::MappingNotFound(_) => BrokerErrorCode::MappingNotFound,
            Self::ArenaAddressMismatch { .. } => BrokerErrorCode::ArenaAddressMismatch,
            Self::Closed => BrokerErrorCode::Closed,
            Self::Internal(_) => BrokerErrorCode::Internal,
            Self::CommitDrainTimeout => BrokerErrorCode::CommitDrainTimeout,
        }
    }

    /// Returns the raw host `errno` if this is a [`BrokerError::Os`] error.
    pub const fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Os { errno, .. } => Some(*errno),
            _ => None,
        }
    }

    /// Constructs a [`BrokerError::Os`] from a raw `errno` and operation description.
    pub fn from_errno(errno: i32, op: &'static str) -> Self {
        let io_err = io::Error::from_raw_os_error(errno);
        Self::Os {
            errno,
            detail: format!("{op}: {io_err}"),
        }
    }

    /// Constructs a [`BrokerError::Os`] from the thread-local `errno`.
    pub fn last_os_error(op: &'static str) -> Self {
        let io_err = io::Error::last_os_error();
        let errno = io_err.raw_os_error().unwrap_or(libc::EIO);
        Self::Os {
            errno,
            detail: format!("{op}: {io_err}"),
        }
    }

    /// Reconstructs a [`BrokerError`] from wire status code, raw `errno`, and detail text.
    pub fn from_wire(code: BrokerErrorCode, errno: i32, detail: String) -> Self {
        match code {
            BrokerErrorCode::Ok => Self::Internal("unexpected Ok error code".into()),
            BrokerErrorCode::OsError => Self::Os { errno, detail },
            BrokerErrorCode::StandbyRestricted => Self::StandbyRestricted,
            BrokerErrorCode::NotActive => Self::NotActive,
            BrokerErrorCode::InvalidFd => Self::InvalidFd(errno as u32),
            BrokerErrorCode::ParamTooLarge => Self::ParamTooLarge {
                len: errno as u32,
                max: 0,
            },
            BrokerErrorCode::ArenaOutOfBounds => Self::ArenaOutOfBounds {
                offset: 0,
                len: 0,
                arena_size: 0,
            },
            BrokerErrorCode::PathNotAllowed => Self::PathNotAllowed(detail),
            BrokerErrorCode::UnsupportedVersion => Self::UnsupportedVersion {
                found: errno as u16,
                expected: crate::protocol::PROTOCOL_VERSION,
            },
            BrokerErrorCode::ProtocolError => Self::Protocol(detail),
            BrokerErrorCode::StandbyAlreadyAttached => Self::StandbyAlreadyAttached,
            BrokerErrorCode::NotStandby => Self::NotStandby,
            BrokerErrorCode::AlreadyActive => Self::AlreadyActive,
            BrokerErrorCode::InvalidArgument => Self::InvalidArgument(detail),
            BrokerErrorCode::Busy => Self::Busy,
            BrokerErrorCode::MappingNotFound => Self::MappingNotFound(errno as u32 as u64),
            BrokerErrorCode::ArenaAddressMismatch => Self::ArenaAddressMismatch {
                expected: 0,
                detail,
            },
            BrokerErrorCode::Closed => Self::Closed,
            BrokerErrorCode::Internal => Self::Internal(detail),
            BrokerErrorCode::CommitDrainTimeout => Self::CommitDrainTimeout,
        }
    }

    /// Returns `(code, errno_or_aux, detail)` suitable for wire serialization.
    pub fn to_wire(&self) -> (BrokerErrorCode, i32, String) {
        let code = self.code();
        let errno = match self {
            Self::Os { errno, .. } => *errno,
            Self::InvalidFd(fd) => *fd as i32,
            Self::ParamTooLarge { len, .. } => *len as i32,
            Self::UnsupportedVersion { found, .. } => i32::from(*found),
            Self::MappingNotFound(id) => (*id as u32) as i32,
            _ => 0,
        };
        (code, errno, self.to_string())
    }
}

impl fmt::Display for BrokerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Os { errno, detail } => write!(f, "host OS error (errno={errno}): {detail}"),
            Self::StandbyRestricted => {
                write!(f, "operation forbidden for standby warden before commit")
            }
            Self::NotActive => write!(f, "warden connection is no longer active"),
            Self::InvalidFd(fd) => write!(f, "invalid or closed broker fd {fd}"),
            Self::ParamTooLarge { len, max } => {
                if *max > 0 {
                    write!(
                        f,
                        "ioctl parameter length {len} exceeds broker maximum {max}"
                    )
                } else {
                    write!(f, "ioctl parameter length {len} exceeds broker maximum")
                }
            }
            Self::ArenaOutOfBounds {
                offset,
                len,
                arena_size,
            } => write!(
                f,
                "arena range [{offset}, + {len}) out of bounds (arena_size={arena_size})"
            ),
            Self::PathNotAllowed(p) => write!(f, "device path not allowed: {p}"),
            Self::UnsupportedVersion { found, expected } => write!(
                f,
                "unsupported protocol version {found} (expected {expected})"
            ),
            Self::Protocol(msg) => write!(f, "broker protocol error: {msg}"),
            Self::StandbyAlreadyAttached => write!(f, "a standby warden is already attached"),
            Self::NotStandby => write!(f, "only a standby warden may call CommitActive"),
            Self::AlreadyActive => write!(f, "an active warden is already attached"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::Busy => write!(
                f,
                "ioctl resources are busy, or a pending commit or fenced ioctl prevents active attach"
            ),
            Self::MappingNotFound(id) => write!(f, "transient mapping {id} not found"),
            Self::ArenaAddressMismatch { expected, detail } => write!(
                f,
                "failed to map shared arena at fixed broker address {expected:#x}: {detail}"
            ),
            Self::Closed => write!(f, "broker connection closed"),
            Self::Internal(msg) => write!(f, "broker internal error: {msg}"),
            Self::CommitDrainTimeout => {
                write!(f, "timed out waiting for ioctls of the fenced epoch")
            }
        }
    }
}

impl std::error::Error for BrokerError {}

impl From<io::Error> for BrokerError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::UnexpectedEof
            || err.kind() == io::ErrorKind::BrokenPipe
            || err.kind() == io::ErrorKind::ConnectionReset
        {
            return Self::Closed;
        }
        let errno = err.raw_os_error().unwrap_or(libc::EIO);
        Self::Os {
            errno,
            detail: err.to_string(),
        }
    }
}
