//! Error types for [`crate::ShardLog`] operations, WAL persistence, and snapshot recovery.

use std::fmt;

use rvisor_protocol::{
    Attempt, LeaderTerm, PlacementEpoch, RequestId, SandboxId, ShardId, WireError, WorkerId,
};

/// Errors returned by [`crate::ShardLog`] mutations, recovery, and compaction.
#[derive(Debug)]
pub enum LogError {
    /// Mutation or term advance carried a stale [`LeaderTerm`].
    StaleLeaderTerm {
        current: LeaderTerm,
        got: LeaderTerm,
    },
    /// Mutation carried a [`LeaderTerm`] ahead of the shard's current term
    /// (call [`crate::ShardLog::advance_leader_term`] first).
    FutureLeaderTerm {
        current: LeaderTerm,
        got: LeaderTerm,
    },
    /// Request targeted a [`ShardId`] that does not match this shard.
    WrongShard { expected: ShardId, got: ShardId },
    /// Create or resume request arrived after its `deadline_unix_ms`.
    RequestExpired {
        request_id: RequestId,
        deadline_unix_ms: u64,
        now_unix_ms: u64,
    },
    /// A retried `RequestId` conflicted with the original mapped `SandboxId`.
    RequestIdConflict {
        request_id: RequestId,
        existing_sandbox_id: SandboxId,
        requested_sandbox_id: SandboxId,
    },
    /// `CreateMode::Resume` targeted a `SandboxId` that is already live in this shard.
    SandboxAlreadyLive(SandboxId),
    /// Referenced `SandboxId` is invalid (for example, sequence 0).
    InvalidSandboxId(SandboxId),
    /// Referenced `SandboxId` does not exist in this shard.
    SandboxNotFound(SandboxId),
    /// Placement or move attempted on a sandbox that is not live (already exited).
    SandboxNotLive(SandboxId),
    /// Move intent attempted on a sandbox that does not yet have a current placement.
    SandboxNotPlaced(SandboxId),
    /// Placement or move epoch was lower than the sandbox's `next_epoch` counter.
    StalePlacementEpoch {
        sandbox_id: SandboxId,
        expected_min: PlacementEpoch,
        got: PlacementEpoch,
    },
    /// Attempted to open a second `MoveIntent` or bypass an open `MoveIntent`.
    MoveIntentAlreadyOpen {
        sandbox_id: SandboxId,
        open_epoch: PlacementEpoch,
    },
    /// Attempted to commit a `MoveIntent` whose worker/attempt/epoch did not match.
    MoveIntentMismatch {
        sandbox_id: SandboxId,
        expected_worker: WorkerId,
        expected_attempt: Attempt,
        expected_epoch: PlacementEpoch,
        got_worker: WorkerId,
        got_attempt: Attempt,
        got_epoch: PlacementEpoch,
    },
    /// `MoveAborted` submitted when no move intent is open for the sandbox.
    NoOpenMoveIntent(SandboxId),
    /// `ExitRecord` did not match the sandbox's current `(worker_id, attempt, epoch)`.
    StaleExit {
        sandbox_id: SandboxId,
        expected: Option<(WorkerId, Attempt, PlacementEpoch)>,
        got: (WorkerId, Attempt, PlacementEpoch),
    },
    /// Monotonic counter overflow (sequence or placement epoch reached `u64::MAX`).
    CounterOverflow(&'static str),
    /// Fixed-layout record encoding or decoding failed.
    Wire(WireError),
    /// On-disk WAL or snapshot file was corrupt or inconsistent.
    Corruption(String),
    /// Underlying filesystem I/O error.
    Io(std::io::Error),
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleLeaderTerm { current, got } => {
                write!(f, "stale leader term: current={}, got={}", current.0, got.0)
            }
            Self::FutureLeaderTerm { current, got } => {
                write!(
                    f,
                    "future leader term: current={}, got={} (advance leader term explicitly)",
                    current.0, got.0
                )
            }
            Self::WrongShard { expected, got } => {
                write!(f, "wrong shard: expected={expected}, got={got}")
            }
            Self::RequestExpired {
                deadline_unix_ms,
                now_unix_ms,
                ..
            } => write!(
                f,
                "request expired: now={now_unix_ms} > deadline={deadline_unix_ms}"
            ),
            Self::RequestIdConflict {
                existing_sandbox_id,
                requested_sandbox_id,
                ..
            } => write!(
                f,
                "request_id conflict: existing={}:{}, requested={}:{}",
                existing_sandbox_id.shard,
                existing_sandbox_id.sequence,
                requested_sandbox_id.shard,
                requested_sandbox_id.sequence
            ),
            Self::SandboxAlreadyLive(id) => {
                write!(f, "sandbox {}:{} is already live", id.shard, id.sequence)
            }
            Self::InvalidSandboxId(id) => {
                write!(f, "invalid sandbox_id {}:{}", id.shard, id.sequence)
            }
            Self::SandboxNotFound(id) => {
                write!(f, "sandbox {}:{} not found", id.shard, id.sequence)
            }
            Self::SandboxNotLive(id) => {
                write!(f, "sandbox {}:{} is not live", id.shard, id.sequence)
            }
            Self::SandboxNotPlaced(id) => {
                write!(
                    f,
                    "sandbox {}:{} has no active placement",
                    id.shard, id.sequence
                )
            }
            Self::StalePlacementEpoch {
                sandbox_id,
                expected_min,
                got,
            } => write!(
                f,
                "stale placement epoch for {}:{}: expected >= {}, got {}",
                sandbox_id.shard, sandbox_id.sequence, expected_min.0, got.0
            ),
            Self::MoveIntentAlreadyOpen {
                sandbox_id,
                open_epoch,
            } => write!(
                f,
                "move intent already open for {}:{} at epoch {}",
                sandbox_id.shard, sandbox_id.sequence, open_epoch.0
            ),
            Self::MoveIntentMismatch {
                sandbox_id,
                expected_worker,
                expected_attempt,
                expected_epoch,
                got_worker,
                got_attempt,
                got_epoch,
            } => write!(
                f,
                "move intent mismatch for {}:{}: expected (worker={}, attempt={}, epoch={}), got (worker={}, attempt={}, epoch={})",
                sandbox_id.shard,
                sandbox_id.sequence,
                expected_worker,
                expected_attempt.0,
                expected_epoch.0,
                got_worker,
                got_attempt.0,
                got_epoch.0
            ),
            Self::NoOpenMoveIntent(id) => {
                write!(f, "no open move intent for {}:{}", id.shard, id.sequence)
            }
            Self::StaleExit {
                sandbox_id,
                expected,
                got,
            } => write!(
                f,
                "stale exit for {}:{}: expected={expected:?}, got=(worker={}, attempt={}, epoch={})",
                sandbox_id.shard, sandbox_id.sequence, got.0, got.1.0, got.2.0
            ),
            Self::CounterOverflow(name) => write!(f, "counter overflow: {name}"),
            Self::Wire(e) => write!(f, "wire error: {e}"),
            Self::Corruption(msg) => write!(f, "log corruption: {msg}"),
            Self::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for LogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wire(e) => Some(e),
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<WireError> for LogError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl From<std::io::Error> for LogError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}
