#![forbid(unsafe_code)]

//! Worker live self-upgrade (`U5`) and instant warden binary pickup (`U6`).
//!
//! Implements:
//! - Deterministic per-job host run directories (`<run_root>/jobs/<shard>-<seq>/{warden.sock,staging,nic}`).
//! - Side-by-side `rvisor-worker` live upgrade (`Active -> Upgrading -> HandedOff` with atomic
//!   rollback to `Active`) transferring live listener and warden control FDs over `AF_UNIX`
//!   `SCM_RIGHTS` via safe `rustix` under `#![forbid(unsafe_code)]`.
//! - Fail-closed `SO_PEERCRED` peer UID verification on the standby receiver.
//! - Instant CD pickup of versioned `rvisor-warden-v<N>` binaries and atomic `rvisor-warden`
//!   symlinks via [`WardenBinaryResolver`].

mod coordinator;
mod layout;
mod reconcile;
mod transport;
mod wire;

use std::fmt;
use std::io;

use rvisor_worker_switch::SwitchUpgradeError;

#[cfg(unix)]
pub use coordinator::{
    CommittedWorkerHandover, ReceivedWorkerHandover, StandbyHandoverSession, recv_worker_handover,
};
pub use coordinator::{
    GpuHandoverAdoptionSummary, WorkerNetHandoverOutcome, WorkerUpgradeCoordinator,
    adopt_handover_gpu_state,
};
pub use layout::{
    JobRunLayout, WardenBinaryResolver, format_job_dir_name, parse_job_dir_name, scan_job_run_dirs,
};
#[cfg(unix)]
pub use reconcile::{AdoptedHandoverJob, HandoverReconciliation, reconcile_committed_handover};
pub use reconcile::{DeadHandoverJob, DeadHandoverJobReason};
#[cfg(unix)]
pub use transport::{
    recv_handover, recv_handover_ack, send_handover, send_handover_ack, send_handover_request,
};
pub use wire::{
    HANDOVER_ACK_MAGIC, HANDOVER_ENVELOPE_MAGIC, HANDOVER_FORMAT_VERSION, HandoverAck,
    HandoverEnvelope, HandoverJobRecord, MAX_FDS_PER_BATCH, MAX_HANDOVER_ACK_BYTES,
    MAX_HANDOVER_ENVELOPE_BYTES, MAX_HANDOVER_FDS, MAX_HANDOVER_JOBS, WorkerUpgradeState,
    handover_job_ids,
};

/// Errors returned by worker live-upgrade and warden binary resolution operations.
#[derive(Debug)]
pub enum UpgradeError {
    /// Underlying host I/O or socket error.
    Io(io::Error),
    /// Wire format, framing, or bounds validation error.
    Protocol(String),
    /// Coordinator state machine transition violation.
    InvalidState {
        expected: WorkerUpgradeState,
        actual: WorkerUpgradeState,
    },
    /// Standby worker explicitly rejected the handover.
    Rejected { reason: String },
    /// Standby receiver rejected a peer whose `SO_PEERCRED` UID did not match `geteuid()`.
    PeerAuthFailed { expected_uid: u32, peer_uid: u32 },
    /// Virtual switch two-phase handover failed.
    SwitchUpgrade(SwitchUpgradeError),
    /// No valid `rvisor-warden` binary could be resolved.
    WardenBinaryNotFound(String),
    /// Operation is not supported on the current operating system.
    Unsupported(&'static str),
}

impl fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "live upgrade I/O error: {err}"),
            Self::Protocol(msg) => write!(f, "live upgrade protocol error: {msg}"),
            Self::InvalidState { expected, actual } => {
                write!(
                    f,
                    "invalid worker upgrade state: expected {expected:?}, got {actual:?}"
                )
            }
            Self::Rejected { reason } => write!(f, "standby worker rejected handover: {reason}"),
            Self::PeerAuthFailed {
                expected_uid,
                peer_uid,
            } => write!(
                f,
                "handover peer UID mismatch: expected {expected_uid}, got {peer_uid}"
            ),
            Self::SwitchUpgrade(err) => write!(f, "switch live upgrade failed: {err}"),
            Self::WardenBinaryNotFound(msg) => write!(f, "warden binary resolution failed: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported on this platform: {msg}"),
        }
    }
}

impl std::error::Error for UpgradeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::SwitchUpgrade(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for UpgradeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<SwitchUpgradeError> for UpgradeError {
    fn from(err: SwitchUpgradeError) -> Self {
        Self::SwitchUpgrade(err)
    }
}
