//! Error types for [`crate::ShardLog`] operations, WAL persistence, and snapshot recovery.

use std::fmt;

use rvisor_protocol::{
    Attempt, ExitReason, JobId, JobKind, JobRuntime, LeaderTerm, PlacementEpoch, RequestId,
    ShardId, WireError, WorkerId, format_worker_id,
};

/// Reason an exit's result blob is rejected by [`crate::ShardLog::append_exit_with_result`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExitResultError {
    /// Result blob failed wire, tag, or digest validation.
    Wire(WireError),
    /// Non-`ImageBuild` job carried a result on an exit whose reason is not
    /// [`ExitReason::Moved`].
    Unexpected { kind: JobKind, reason: ExitReason },
}

impl ExitResultError {
    pub(crate) fn into_log_error(self, job_id: JobId) -> LogError {
        match self {
            Self::Wire(e) => LogError::Wire(e),
            Self::Unexpected { kind, reason } => LogError::UnexpectedExitResult {
                job_id,
                kind,
                reason,
            },
        }
    }
}

impl fmt::Display for ExitResultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(e) => write!(f, "wire error: {e}"),
            Self::Unexpected { kind, reason } => {
                write!(
                    f,
                    "unexpected exit result for {kind:?} job with reason {reason:?}"
                )
            }
        }
    }
}

impl std::error::Error for ExitResultError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wire(e) => Some(e),
            Self::Unexpected { .. } => None,
        }
    }
}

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
    /// A retried `RequestId` conflicted with the original mapped `JobId`.
    RequestIdConflict {
        request_id: RequestId,
        existing_job_id: JobId,
        requested_job_id: JobId,
    },
    /// `CreateMode::Resume` targeted a `JobId` that is already live in this shard.
    JobAlreadyLive(JobId),
    /// `CreateMode::Resume` carried a different [`JobKind`] than the job was created with.
    JobKindMismatch {
        job_id: JobId,
        expected: JobKind,
        got: JobKind,
    },
    /// `CreateMode::Resume` carried a different [`JobRuntime`] than the job was created with.
    JobRuntimeMismatch {
        job_id: JobId,
        expected: JobRuntime,
        got: JobRuntime,
    },
    /// A resume named a different tenant than the job belongs to.
    ResumeTenantMismatch(JobId),
    /// The resume named a stale incarnation or the job's last exit was not a clean stop.
    ResumePreconditionFailed {
        job_id: JobId,
        expected_incarnation: u64,
        actual_incarnation: u64,
        last_exit_reason: Option<ExitReason>,
    },
    /// A fresh resume of a stopped job named no manifest.
    ResumeMissingManifest(JobId),
    /// Referenced `JobId` is invalid (for example, sequence 0).
    InvalidJobId(JobId),
    /// Referenced `JobId` does not exist in this shard.
    JobNotFound(JobId),
    /// Placement or move attempted on a job that is not live (already exited).
    JobNotLive(JobId),
    /// Move intent attempted on a job that does not yet have a current placement.
    JobNotPlaced(JobId),
    /// Placement or move epoch was lower than the job's `next_epoch` counter.
    StalePlacementEpoch {
        job_id: JobId,
        expected_min: PlacementEpoch,
        got: PlacementEpoch,
    },
    /// Attempted to open a second `MoveIntent` or bypass an open `MoveIntent`.
    MoveIntentAlreadyOpen {
        job_id: JobId,
        open_epoch: PlacementEpoch,
    },
    /// Attempted to commit or abort a `MoveIntent` whose worker/attempt/epoch did not match.
    MoveIntentMismatch {
        job_id: JobId,
        expected_worker: WorkerId,
        expected_attempt: Attempt,
        expected_epoch: PlacementEpoch,
        got_worker: WorkerId,
        got_attempt: Attempt,
        got_epoch: PlacementEpoch,
    },
    /// `MoveAborted` submitted when no move intent is open for the job.
    NoOpenMoveIntent(JobId),
    /// `ExitRecord` did not match the job's current `(worker_id, attempt, epoch)`.
    StaleExit {
        job_id: JobId,
        expected: Option<(WorkerId, Attempt, PlacementEpoch)>,
        got: (WorkerId, Attempt, PlacementEpoch),
    },
    /// Non-zero `result` supplied on a non-`ImageBuild` job's exit whose reason is not
    /// [`ExitReason::Moved`].
    UnexpectedExitResult {
        job_id: JobId,
        kind: JobKind,
        reason: ExitReason,
    },
    /// Requested operation requires a higher shard state-machine version than the shard's
    /// current effective version (e.g., mixed-version Raft group with a v1 voter).
    UnsupportedCapability {
        feature: &'static str,
        required: u16,
        effective: u16,
    },
    /// Atomic gang placement batch failed pre-validation; zero jobs were mutated.
    GangPlacementRejected { group_id: u64, reason: String },
    /// `JobGroup` registration or lookup conflict (duplicate group, unknown member, etc.).
    GroupConflict { group_id: u64, reason: String },
    /// Monotonic counter overflow (sequence or placement epoch reached `u64::MAX`).
    CounterOverflow(&'static str),
    /// Fixed-layout record encoding or decoding failed.
    Wire(WireError),
    /// On-disk WAL or snapshot file was corrupt or inconsistent.
    Corruption(String),
    /// Underlying filesystem I/O error.
    Io(std::io::Error),
}

fn placement_text((worker, attempt, epoch): (WorkerId, Attempt, PlacementEpoch)) -> String {
    format!(
        "(worker={}, attempt={}, epoch={})",
        format_worker_id(worker),
        attempt.0,
        epoch.0
    )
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
                existing_job_id,
                requested_job_id,
                ..
            } => write!(
                f,
                "request_id conflict: existing={existing_job_id}, requested={requested_job_id}"
            ),
            Self::JobAlreadyLive(id) => {
                write!(f, "job {} is already live", id)
            }
            Self::JobKindMismatch {
                job_id,
                expected,
                got,
            } => write!(
                f,
                "job kind mismatch for {}: expected={expected:?}, got={got:?}",
                job_id
            ),
            Self::JobRuntimeMismatch {
                job_id,
                expected,
                got,
            } => write!(
                f,
                "job runtime mismatch for {}: expected={expected:?}, got={got:?}",
                job_id
            ),
            Self::ResumeTenantMismatch(id) => {
                write!(
                    f,
                    "resume precondition failed for {id}: job belongs to another tenant"
                )
            }
            Self::ResumePreconditionFailed {
                job_id,
                expected_incarnation,
                actual_incarnation,
                last_exit_reason,
            } => write!(
                f,
                "resume precondition failed for {}: expected_incarnation={expected_incarnation}, actual_incarnation={actual_incarnation}, last_exit_reason={last_exit_reason:?}",
                job_id
            ),
            Self::ResumeMissingManifest(id) => {
                write!(
                    f,
                    "resume precondition failed for {id}: a resume must name its manifest"
                )
            }
            Self::InvalidJobId(id) => {
                write!(f, "invalid job_id {}", id)
            }
            Self::JobNotFound(id) => {
                write!(f, "job {} not found", id)
            }
            Self::JobNotLive(id) => {
                write!(f, "job {} is not live", id)
            }
            Self::JobNotPlaced(id) => {
                write!(f, "job {} has no active placement", id)
            }
            Self::StalePlacementEpoch {
                job_id,
                expected_min,
                got,
            } => write!(
                f,
                "stale placement epoch for {}: expected >= {}, got {}",
                job_id, expected_min.0, got.0
            ),
            Self::MoveIntentAlreadyOpen { job_id, open_epoch } => write!(
                f,
                "move intent already open for {} at epoch {}",
                job_id, open_epoch.0
            ),
            Self::MoveIntentMismatch {
                job_id,
                expected_worker,
                expected_attempt,
                expected_epoch,
                got_worker,
                got_attempt,
                got_epoch,
            } => write!(
                f,
                "move intent mismatch for {}: expected {}, got {}",
                job_id,
                placement_text((*expected_worker, *expected_attempt, *expected_epoch)),
                placement_text((*got_worker, *got_attempt, *got_epoch))
            ),
            Self::NoOpenMoveIntent(id) => {
                write!(f, "no open move intent for {}", id)
            }
            Self::StaleExit {
                job_id,
                expected,
                got,
            } => write!(
                f,
                "stale exit for {}: expected={}, got={}",
                job_id,
                expected.map_or_else(|| "none".to_owned(), placement_text),
                placement_text(*got)
            ),
            Self::UnexpectedExitResult {
                job_id,
                kind,
                reason,
            } => write!(
                f,
                "unexpected exit result for {kind:?} job {} with reason {reason:?}",
                job_id
            ),
            Self::UnsupportedCapability {
                feature,
                required,
                effective,
            } => write!(
                f,
                "shard capability unsupported for {feature}: requires sm v{required}, effective sm v{effective}"
            ),
            Self::GangPlacementRejected { group_id, reason } => {
                write!(f, "gang placement rejected for group {group_id}: {reason}")
            }
            Self::GroupConflict { group_id, reason } => {
                write!(f, "group conflict for group {group_id}: {reason}")
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every message that names a job, whole. The API and the scheduler classify a remote log
    /// error by the words around the id (`job … not found`, `request_id conflict:`,
    /// `expected >= `), so those words are part of what this pins.
    #[test]
    fn messages_that_name_a_job_print_its_text_form() {
        let id = JobId::new(3, 5);
        let got = (9, Attempt(2), PlacementEpoch(4));
        let table = [
            (
                LogError::RequestIdConflict {
                    request_id: [0; 16],
                    existing_job_id: id,
                    requested_job_id: JobId::new(3, 6),
                },
                "request_id conflict: existing=job-001g000000000005, requested=job-001g000000000006",
            ),
            (
                LogError::JobAlreadyLive(id),
                "job job-001g000000000005 is already live",
            ),
            (
                LogError::JobKindMismatch {
                    job_id: id,
                    expected: JobKind::Sandbox,
                    got: JobKind::ImageBuild,
                },
                "job kind mismatch for job-001g000000000005: expected=Sandbox, got=ImageBuild",
            ),
            (
                LogError::JobRuntimeMismatch {
                    job_id: id,
                    expected: JobRuntime::Rvisor,
                    got: JobRuntime::Bare,
                },
                "job runtime mismatch for job-001g000000000005: expected=Rvisor, got=Bare",
            ),
            (
                LogError::ResumeTenantMismatch(id),
                "resume precondition failed for job-001g000000000005: job belongs to another tenant",
            ),
            (
                LogError::ResumePreconditionFailed {
                    job_id: id,
                    expected_incarnation: 2,
                    actual_incarnation: 3,
                    last_exit_reason: Some(ExitReason::Moved),
                },
                "resume precondition failed for job-001g000000000005: expected_incarnation=2, actual_incarnation=3, last_exit_reason=Some(Moved)",
            ),
            (
                LogError::ResumeMissingManifest(id),
                "resume precondition failed for job-001g000000000005: a resume must name its manifest",
            ),
            (
                LogError::InvalidJobId(id),
                "invalid job_id job-001g000000000005",
            ),
            (
                LogError::JobNotFound(id),
                "job job-001g000000000005 not found",
            ),
            (
                LogError::JobNotLive(id),
                "job job-001g000000000005 is not live",
            ),
            (
                LogError::JobNotPlaced(id),
                "job job-001g000000000005 has no active placement",
            ),
            (
                LogError::StalePlacementEpoch {
                    job_id: id,
                    expected_min: PlacementEpoch(7),
                    got: PlacementEpoch(3),
                },
                "stale placement epoch for job-001g000000000005: expected >= 7, got 3",
            ),
            (
                LogError::MoveIntentAlreadyOpen {
                    job_id: id,
                    open_epoch: PlacementEpoch(4),
                },
                "move intent already open for job-001g000000000005 at epoch 4",
            ),
            (
                LogError::MoveIntentMismatch {
                    job_id: id,
                    expected_worker: 8,
                    expected_attempt: Attempt(1),
                    expected_epoch: PlacementEpoch(3),
                    got_worker: 9,
                    got_attempt: Attempt(2),
                    got_epoch: PlacementEpoch(4),
                },
                "move intent mismatch for job-001g000000000005: expected (worker=worker-0000000000008, attempt=1, epoch=3), got (worker=worker-0000000000009, attempt=2, epoch=4)",
            ),
            (
                LogError::NoOpenMoveIntent(id),
                "no open move intent for job-001g000000000005",
            ),
            (
                LogError::StaleExit {
                    job_id: id,
                    expected: None,
                    got,
                },
                "stale exit for job-001g000000000005: expected=none, got=(worker=worker-0000000000009, attempt=2, epoch=4)",
            ),
            (
                LogError::StaleExit {
                    job_id: id,
                    expected: Some((8, Attempt(1), PlacementEpoch(3))),
                    got,
                },
                "stale exit for job-001g000000000005: expected=(worker=worker-0000000000008, attempt=1, epoch=3), got=(worker=worker-0000000000009, attempt=2, epoch=4)",
            ),
            (
                LogError::UnexpectedExitResult {
                    job_id: id,
                    kind: JobKind::Sandbox,
                    reason: ExitReason::Exited,
                },
                "unexpected exit result for Sandbox job job-001g000000000005 with reason Exited",
            ),
        ];
        for (err, text) in table {
            assert_eq!(err.to_string(), text);
        }
    }
}
