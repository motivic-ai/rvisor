//! Error types and wire status mappings for `rvisor-infra-data`.

use std::fmt;
use std::io;

use rvisor_blob::BlobError;
use rvisor_protocol::WireError;

/// Wire status code carried in `RVDT` v2 response frame headers.
#[repr(u16)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum StatusCode {
    Ok = 0,
    InvalidFrame = 1,
    InvalidArgument = 2,
    NotFound = 3,
    KindMismatch = 4,
    AlreadyExists = 5,
    RingLagged = 6,
    LockContended = 7,
    LockExpired = 8,
    LockTaken = 9,
    LockNotHeld = 10,
    FutureAlreadyResolved = 11,
    Unauthorized = 12,
    CasMismatch = 13,
    BoundViolated = 14,
    TxConflict = 15,
    Timeout = 16,
    Cancelled = 17,
    NotLeader = 18,
    InternalError = 19,
    Draining = 20,
    FencingTokenStale = 21,
}

impl StatusCode {
    pub const fn from_u16(raw: u16) -> Option<Self> {
        match raw {
            0 => Some(Self::Ok),
            1 => Some(Self::InvalidFrame),
            2 => Some(Self::InvalidArgument),
            3 => Some(Self::NotFound),
            4 => Some(Self::KindMismatch),
            5 => Some(Self::AlreadyExists),
            6 => Some(Self::RingLagged),
            7 => Some(Self::LockContended),
            8 => Some(Self::LockExpired),
            9 => Some(Self::LockTaken),
            10 => Some(Self::LockNotHeld),
            11 => Some(Self::FutureAlreadyResolved),
            12 => Some(Self::Unauthorized),
            13 => Some(Self::CasMismatch),
            14 => Some(Self::BoundViolated),
            15 => Some(Self::TxConflict),
            16 => Some(Self::Timeout),
            17 => Some(Self::Cancelled),
            18 => Some(Self::NotLeader),
            19 => Some(Self::InternalError),
            20 => Some(Self::Draining),
            21 => Some(Self::FencingTokenStale),
            _ => None,
        }
    }
}

/// Structured error returned by `rvisor-infra-data` service, WAL, wire codec, and client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DataError {
    InvalidFrame(String),
    InvalidArgument(String),
    NotFound(String),
    KindMismatch(String),
    AlreadyExists(String),
    RingLagged {
        requested_seq: u64,
        earliest_seq: u64,
        tail_seq: u64,
        msg: String,
    },
    LockContended {
        current_token: u64,
        expires_at_ms: u64,
        msg: String,
    },
    LockExpired {
        expired_at_ms: u64,
        last_token: u64,
        msg: String,
    },
    LockTaken {
        current_token: u64,
        current_holder: String,
        msg: String,
    },
    LockNotHeld(String),
    FutureAlreadyResolved(String),
    Unauthorized(String),
    CasMismatch(String),
    BoundViolated {
        current_value: i64,
        min_val: Option<i64>,
        max_val: Option<i64>,
        msg: String,
    },
    TxConflict(String),
    Timeout(String),
    Cancelled(String),
    NotLeader {
        leader_addr: String,
        msg: String,
    },
    InternalError(String),
    Draining(String),
    FencingTokenStale(String),
    Io(String),
}

impl DataError {
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::InvalidFrame(_) => StatusCode::InvalidFrame,
            Self::InvalidArgument(_) => StatusCode::InvalidArgument,
            Self::NotFound(_) => StatusCode::NotFound,
            Self::KindMismatch(_) => StatusCode::KindMismatch,
            Self::AlreadyExists(_) => StatusCode::AlreadyExists,
            Self::RingLagged { .. } => StatusCode::RingLagged,
            Self::LockContended { .. } => StatusCode::LockContended,
            Self::LockExpired { .. } => StatusCode::LockExpired,
            Self::LockTaken { .. } => StatusCode::LockTaken,
            Self::LockNotHeld(_) => StatusCode::LockNotHeld,
            Self::FutureAlreadyResolved(_) => StatusCode::FutureAlreadyResolved,
            Self::Unauthorized(_) => StatusCode::Unauthorized,
            Self::CasMismatch(_) => StatusCode::CasMismatch,
            Self::BoundViolated { .. } => StatusCode::BoundViolated,
            Self::TxConflict(_) => StatusCode::TxConflict,
            Self::Timeout(_) => StatusCode::Timeout,
            Self::Cancelled(_) => StatusCode::Cancelled,
            Self::NotLeader { .. } => StatusCode::NotLeader,
            Self::InternalError(_) | Self::Io(_) => StatusCode::InternalError,
            Self::Draining(_) => StatusCode::Draining,
            Self::FencingTokenStale(_) => StatusCode::FencingTokenStale,
        }
    }

    /// For an error a client got back from a mutating request: `true` when the request may
    /// still have been applied (`Timeout`, or the connection failed after the request was
    /// sent), so it must be read back before it is resent. Every other error means not
    /// applied. `WIRE_PROTOCOL.md` section 3 has the table.
    pub const fn outcome_unknown(&self) -> bool {
        matches!(self, Self::Timeout(_) | Self::Io(_))
    }
}

impl fmt::Display for DataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFrame(m) => write!(f, "invalid frame: {m}"),
            Self::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::KindMismatch(m) => write!(f, "kind mismatch: {m}"),
            Self::AlreadyExists(m) => write!(f, "already exists: {m}"),
            Self::RingLagged {
                requested_seq,
                earliest_seq,
                tail_seq,
                msg,
            } => write!(
                f,
                "ring lagged (requested={requested_seq}, earliest={earliest_seq}, tail={tail_seq}): {msg}"
            ),
            Self::LockContended {
                current_token,
                expires_at_ms,
                msg,
            } => write!(
                f,
                "lock contended (token={current_token}, expires_at_ms={expires_at_ms}): {msg}"
            ),
            Self::LockExpired {
                expired_at_ms,
                last_token,
                msg,
            } => write!(
                f,
                "lock expired (expired_at_ms={expired_at_ms}, last_token={last_token}): {msg}"
            ),
            Self::LockTaken {
                current_token,
                current_holder,
                msg,
            } => write!(
                f,
                "lock taken by '{current_holder}' (token={current_token}): {msg}"
            ),
            Self::LockNotHeld(m) => write!(f, "lock not held: {m}"),
            Self::FutureAlreadyResolved(m) => write!(f, "future already resolved: {m}"),
            Self::Unauthorized(m) => write!(f, "unauthorized: {m}"),
            Self::CasMismatch(m) => write!(f, "cas mismatch: {m}"),
            Self::BoundViolated {
                current_value,
                min_val,
                max_val,
                msg,
            } => write!(
                f,
                "bound violated (current={current_value}, min={min_val:?}, max={max_val:?}): {msg}"
            ),
            Self::TxConflict(m) => write!(f, "transaction conflict: {m}"),
            Self::Timeout(m) => write!(f, "timeout: {m}"),
            Self::Cancelled(m) => write!(f, "cancelled: {m}"),
            Self::NotLeader { leader_addr, msg } => {
                write!(f, "not leader (leader={leader_addr}): {msg}")
            }
            Self::InternalError(m) => write!(f, "internal error: {m}"),
            Self::Draining(m) => write!(f, "server draining: {m}"),
            Self::FencingTokenStale(m) => write!(f, "fencing token stale: {m}"),
            Self::Io(m) => write!(f, "io error: {m}"),
        }
    }
}

impl std::error::Error for DataError {}

impl From<io::Error> for DataError {
    fn from(err: io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<WireError> for DataError {
    fn from(err: WireError) -> Self {
        Self::InvalidFrame(err.to_string())
    }
}

impl From<BlobError> for DataError {
    fn from(err: BlobError) -> Self {
        Self::InternalError(format!("blob store error: {err}"))
    }
}
