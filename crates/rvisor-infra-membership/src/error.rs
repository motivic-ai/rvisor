//! Error types for `rvisor-infra-membership`.

use std::fmt;
use std::io;

use rvisor_infra_log::raft::{NodeId, RaftError};
use rvisor_protocol::{LeaderTerm, LeaseTerm, WireError, WorkerId, format_worker_id};

use crate::mtls::MembershipMtlsError;
use crate::types::{DepartureReason, RegionState};

/// Structured error code transmitted in `"RVMB"` RPC replies.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum RpcErrorCode {
    NotLeader = 1,
    StaleLeaseTerm = 2,
    WorkerNotFound = 3,
    WorkerDeparted = 4,
    IncompatibleProtocolVersion = 5,
    InvalidRequest = 6,
    Timeout = 7,
    Internal = 8,
    RegionEpochConflict = 9,
    InvalidRegionTransition = 10,
}

impl RpcErrorCode {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            1 => Ok(Self::NotLeader),
            2 => Ok(Self::StaleLeaseTerm),
            3 => Ok(Self::WorkerNotFound),
            4 => Ok(Self::WorkerDeparted),
            5 => Ok(Self::IncompatibleProtocolVersion),
            6 => Ok(Self::InvalidRequest),
            7 => Ok(Self::Timeout),
            8 => Ok(Self::Internal),
            9 => Ok(Self::RegionEpochConflict),
            10 => Ok(Self::InvalidRegionTransition),
            other => Err(WireError::InvalidDiscriminant {
                field: "membership.rpc_error_code",
                value: u64::from(other),
            }),
        }
    }
}

/// Structured error payload returned inside `"RVMB"` RPC responses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RpcErrorInfo {
    pub code: RpcErrorCode,
    pub leader_hint: Option<NodeId>,
    pub message: String,
}

impl RpcErrorInfo {
    pub fn from_error(err: &MembershipError) -> Self {
        match err {
            MembershipError::NotLeader { leader_hint, .. } => Self {
                code: RpcErrorCode::NotLeader,
                leader_hint: *leader_hint,
                message: err.to_string(),
            },
            MembershipError::StaleLeaseTerm { .. } => Self {
                code: RpcErrorCode::StaleLeaseTerm,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::WorkerNotFound(_) => Self {
                code: RpcErrorCode::WorkerNotFound,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::WorkerDeparted { .. } => Self {
                code: RpcErrorCode::WorkerDeparted,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::IncompatibleProtocolVersion { .. } => Self {
                code: RpcErrorCode::IncompatibleProtocolVersion,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::InvalidConfig(_) | MembershipError::InvalidRequest(_) => Self {
                code: RpcErrorCode::InvalidRequest,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::RegionEpochConflict { .. } => Self {
                code: RpcErrorCode::RegionEpochConflict,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::InvalidRegionTransition { .. } => Self {
                code: RpcErrorCode::InvalidRegionTransition,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::Timeout => Self {
                code: RpcErrorCode::Timeout,
                leader_hint: None,
                message: err.to_string(),
            },
            MembershipError::Remote {
                code,
                leader_hint,
                message,
            } => Self {
                code: *code,
                leader_hint: *leader_hint,
                message: message.clone(),
            },
            _ => Self {
                code: RpcErrorCode::Internal,
                leader_hint: None,
                message: err.to_string(),
            },
        }
    }

    pub fn into_error(self) -> MembershipError {
        match self.code {
            RpcErrorCode::NotLeader => MembershipError::NotLeader {
                leader_hint: self.leader_hint,
                current_term: LeaderTerm(0),
            },
            RpcErrorCode::Timeout => MembershipError::Timeout,
            other => MembershipError::Remote {
                code: other,
                leader_hint: self.leader_hint,
                message: self.message,
            },
        }
    }
}

/// Errors produced by membership state machine operations, Raft replication,
/// and the `"RVMB"` TCP RPC server/client.
#[derive(Debug)]
pub enum MembershipError {
    /// This node is not currently the Raft leader for the membership group.
    NotLeader {
        leader_hint: Option<NodeId>,
        current_term: LeaderTerm,
    },
    /// Worker presented a stale or mismatched lease term.
    StaleLeaseTerm {
        worker_id: WorkerId,
        expected: LeaseTerm,
        actual: LeaseTerm,
    },
    /// No worker exists with this [`WorkerId`].
    WorkerNotFound(WorkerId),
    /// Operation targeted a worker that has already departed.
    WorkerDeparted {
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        reason: DepartureReason,
    },
    /// Worker advertised a protocol version range disjoint from the supported window.
    IncompatibleProtocolVersion { min: u16, max: u16 },
    /// Invalid membership node or server configuration.
    InvalidConfig(String),
    /// Malformed or out-of-bounds client request.
    InvalidRequest(String),
    /// Region status update failed optimistic CAS fencing because `expected_epoch`
    /// did not match the region's `current_epoch`.
    RegionEpochConflict {
        region_id: String,
        current_epoch: u64,
        expected_epoch: u64,
    },
    /// Region status update attempted a disallowed lifecycle transition (e.g.
    /// direct `Blackout -> Healthy` without passing through `Recovering`).
    InvalidRegionTransition {
        region_id: String,
        from: RegionState,
        to: RegionState,
    },
    /// OS cryptographic entropy (`/dev/urandom`) could not be read for tunnel key generation.
    EntropyUnavailable(String),
    /// Operation timed out waiting for consensus or network I/O.
    Timeout,
    /// Underlying membership node or stream has been shut down.
    Stopped,
    /// Client TCP stream was poisoned after an I/O error, mid-frame timeout,
    /// framing error, or correlation mismatch; caller must reconnect.
    ConnectionPoisoned,
    /// Underlying Raft consensus engine error.
    Raft(RaftError),
    /// Binary wire framing or decoding error.
    Wire(WireError),
    /// Frame payload length exceeded [`crate::wire::MAX_MEMBERSHIP_FRAME_PAYLOAD`].
    FrameTooLarge { len: u32, max: u32 },
    /// Underlying socket or filesystem I/O error.
    Io(io::Error),
    /// SPIFFE X.509-SVID mTLS 1.3 configuration, handshake, or peer authorization error.
    Mtls(MembershipMtlsError),
    /// Remote RPC server returned an error response.
    Remote {
        code: RpcErrorCode,
        leader_hint: Option<NodeId>,
        message: String,
    },
}

impl fmt::Display for MembershipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLeader {
                leader_hint,
                current_term,
            } => write!(
                f,
                "not membership leader (term={}, hint={leader_hint:?})",
                current_term.0
            ),
            Self::StaleLeaseTerm {
                worker_id,
                expected,
                actual,
            } => write!(
                f,
                "stale lease term for worker {}: expected={}, actual={}",
                format_worker_id(*worker_id),
                expected.0,
                actual.0
            ),
            Self::WorkerNotFound(id) => write!(f, "worker {} not found", format_worker_id(*id)),
            Self::WorkerDeparted {
                worker_id,
                lease_term,
                reason,
            } => write!(
                f,
                "worker {} (lease_term={}) has already departed ({reason:?})",
                format_worker_id(*worker_id),
                lease_term.0
            ),
            Self::IncompatibleProtocolVersion { min, max } => {
                write!(
                    f,
                    "incompatible worker protocol version range [{min}, {max}]"
                )
            }
            Self::InvalidConfig(msg) => write!(f, "invalid membership config: {msg}"),
            Self::InvalidRequest(msg) => write!(f, "invalid membership request: {msg}"),
            Self::RegionEpochConflict {
                region_id,
                current_epoch,
                expected_epoch,
            } => write!(
                f,
                "region {region_id} epoch conflict: current={current_epoch}, expected={expected_epoch}"
            ),
            Self::InvalidRegionTransition {
                region_id,
                from,
                to,
            } => write!(
                f,
                "invalid region {region_id} state transition: {from} -> {to}"
            ),
            Self::EntropyUnavailable(msg) => write!(f, "tunnel key entropy unavailable: {msg}"),
            Self::Timeout => write!(f, "membership operation timed out"),
            Self::Stopped => write!(f, "membership service stopped"),
            Self::ConnectionPoisoned => {
                write!(
                    f,
                    "membership client connection poisoned; reconnect required"
                )
            }
            Self::Raft(e) => write!(f, "membership raft error: {e}"),
            Self::Wire(e) => write!(f, "membership wire error: {e}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "membership frame payload too large: {len} > {max}")
            }
            Self::Io(e) => write!(f, "membership io error: {e}"),
            Self::Mtls(e) => write!(f, "membership mTLS error: {e}"),
            Self::Remote { code, message, .. } => {
                write!(f, "membership remote error ({code:?}): {message}")
            }
        }
    }
}

impl std::error::Error for MembershipError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Raft(e) => Some(e),
            Self::Wire(e) => Some(e),
            Self::Io(e) => Some(e),
            Self::Mtls(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for MembershipError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<MembershipMtlsError> for MembershipError {
    fn from(err: MembershipMtlsError) -> Self {
        Self::Mtls(err)
    }
}

impl From<WireError> for MembershipError {
    fn from(err: WireError) -> Self {
        match err {
            WireError::FrameTooLarge { len, max } => Self::FrameTooLarge { len, max },
            other => Self::Wire(other),
        }
    }
}

impl From<RaftError> for MembershipError {
    fn from(err: RaftError) -> Self {
        match err {
            RaftError::NotLeader {
                leader_hint,
                current_term,
            } => Self::NotLeader {
                leader_hint,
                current_term,
            },
            // A resent membership command is harmless: each is fenced by a lease term, sets a
            // value, or (Join) supersedes the earlier lease. `Timeout` is the retryable code
            // that N-1 peers already decode.
            RaftError::Timeout | RaftError::OutcomeUnknown { .. } => Self::Timeout,
            RaftError::NodeStopped => Self::Stopped,
            other => Self::Raft(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_that_name_a_worker_print_its_text_form() {
        let cases = [
            (
                MembershipError::StaleLeaseTerm {
                    worker_id: 400,
                    expected: LeaseTerm(3),
                    actual: LeaseTerm(2),
                },
                "stale lease term for worker worker-00000000000cg: expected=3, actual=2",
            ),
            (
                MembershipError::WorkerNotFound(u64::MAX),
                "worker worker-fzzzzzzzzzzzz not found",
            ),
            (
                MembershipError::WorkerDeparted {
                    worker_id: 400,
                    lease_term: LeaseTerm(3),
                    reason: DepartureReason::LeaseExpired,
                },
                "worker worker-00000000000cg (lease_term=3) has already departed (LeaseExpired)",
            ),
        ];
        for (err, text) in cases {
            assert_eq!(err.to_string(), text);
        }
    }
}
