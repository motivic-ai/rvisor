//! Group fate-sharing coordinator for `JobGroup` member exits (`#2901`).

use rvisor_protocol::{ExitReason, GroupFateSharing, JobGroupSpec, JobId};

/// Coordinated action to apply to surviving peers when a `JobGroup` member exits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GangFateAction {
    /// No peer action required (independent policy, clean exit 0, or no surviving peers).
    None,
    /// Terminate all surviving peers because a member failed or was killed.
    TerminatePeers {
        group_id: u64,
        trigger_job: JobId,
        reason: ExitReason,
        peers: Vec<JobId>,
    },
    /// Checkpoint and restart the gang together because a member failed, was killed, or
    /// was preempted/stopped.
    CheckpointRestartGroup {
        group_id: u64,
        trigger_job: JobId,
        reason: ExitReason,
        peers: Vec<JobId>,
    },
}

/// Evaluate whether `member_job_id` exiting with `(exit_reason, exit_code)` triggers
/// fate-sharing against `active_peers` under `spec.fate_sharing`.
///
/// Normal exit (`ExitReason::Exited` with `exit_code == 0`) never triggers failure
/// fate-sharing. Non-zero exits, `Failed`, `Killed`, and `Signaled` trigger both
/// `TerminateGroup` and `CheckpointRestart`; `ExitReason::Moved` (preemption/stop)
/// triggers `CheckpointRestart` only.
pub fn evaluate_member_exit(
    spec: &JobGroupSpec,
    member_job_id: JobId,
    exit_reason: ExitReason,
    exit_code: i32,
    active_peers: &[JobId],
) -> GangFateAction {
    if spec.fate_sharing == GroupFateSharing::Independent {
        return GangFateAction::None;
    }

    let peers: Vec<JobId> = active_peers
        .iter()
        .copied()
        .filter(|&peer| peer != member_job_id)
        .collect();
    if peers.is_empty() {
        return GangFateAction::None;
    }

    let is_failure_or_kill = matches!(
        exit_reason,
        ExitReason::Failed | ExitReason::Killed | ExitReason::Signaled
    ) || (exit_reason == ExitReason::Exited && exit_code != 0);

    match spec.fate_sharing {
        GroupFateSharing::Independent => GangFateAction::None,
        GroupFateSharing::TerminateGroup => {
            if is_failure_or_kill {
                GangFateAction::TerminatePeers {
                    group_id: spec.group_id,
                    trigger_job: member_job_id,
                    reason: exit_reason,
                    peers,
                }
            } else {
                GangFateAction::None
            }
        }
        GroupFateSharing::CheckpointRestart => {
            if is_failure_or_kill || exit_reason == ExitReason::Moved {
                GangFateAction::CheckpointRestartGroup {
                    group_id: spec.group_id,
                    trigger_job: member_job_id,
                    reason: exit_reason,
                    peers,
                }
            } else {
                GangFateAction::None
            }
        }
    }
}
