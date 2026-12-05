//! Wave 4 in-place rollback control request and reply types (`#3163`).
//!
//! Kept in a dedicated channel alongside [`super::ControlCommand`] so `rvisor-warden`
//! handles in-place rollback on its live supervisor loop without breaking other
//! `ControlCommand` consumers (`rvisor-vivid`).

use std::sync::mpsc;

use rvisor_protocol::{BlobId, JobId, PlacementEpoch};

/// Request to roll a running sandbox back in place to a target snapshot manifest
/// under the exact same `job_id`, warden process, control socket, and NIC.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RollbackRequest {
    /// Placement epoch that must match the running sandbox's epoch.
    pub epoch: PlacementEpoch,
    /// Target snapshot manifest `BlobId` to load in place.
    pub manifest: BlobId,
}

/// Reply returned once an in-place [`RollbackRequest`] has paused the prior guest,
/// discarded dirty upper RAM + overlay FS, and resumed the target snapshot.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RollbackCommitted {
    /// Target snapshot manifest `BlobId` that was restored.
    pub manifest: BlobId,
    /// Preserved sandbox `JobId`.
    pub effective_job_id: JobId,
    /// Active sandbox epoch after rollback.
    pub sandbox_epoch: u64,
    /// `true` if the target snapshot included GPU state and ran the GPU restore hook.
    pub restored_gpu: bool,
    /// Residual live `ExtentPool` frames observed after tearing down the prior guest (`0` on clean swap).
    pub prior_live_frames_after_teardown: usize,
}

/// Reply type delivered to a [`RollbackRequest`] submitter.
pub type RollbackReply = Result<RollbackCommitted, (i32, String)>;

/// Queued in-place rollback request delivered to the warden supervisor loop.
pub struct PendingRollback {
    pub request: RollbackRequest,
    reply: mpsc::Sender<RollbackReply>,
}

impl PendingRollback {
    pub(super) fn new(request: RollbackRequest) -> (Self, mpsc::Receiver<RollbackReply>) {
        let (reply, rx) = mpsc::channel();
        (Self { request, reply }, rx)
    }

    /// Complete the rollback request with `result`.
    pub fn respond(self, result: RollbackReply) {
        let _ = self.reply.send(result);
    }
}
