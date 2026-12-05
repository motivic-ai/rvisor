//! Worker-to-warden bridge for managed streaming/background exec handles (`#2894`).
//!
//! Each inbound [`WorkerMessage::ExecHandleRequest`] opens a dedicated warden control
//! socket connection fenced by `(job_id, epoch)`, keeping supervisor lease renewals and
//! termination independent.

mod bridge;

#[cfg(test)]
mod tests;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rvisor_protocol::{
    JobId, JobRuntime, PROTOCOL_VERSION, PlacementEpoch, WorkerExecHandleOp,
    WorkerExecHandleRequest, WorkerExecHandleResponse, WorkerExecHandleResult, WorkerMessage,
};

use crate::supervisor::SandboxControl;
use crate::wire::FrameWriter;

use super::WorkerShared;

#[derive(Copy, Clone)]
pub(super) struct Placement {
    pub(super) job_id: JobId,
    pub(super) epoch: PlacementEpoch,
}

impl Placement {
    pub(super) fn lookup(
        &self,
        shared: &WorkerShared,
    ) -> Result<(PathBuf, Arc<SandboxControl>), WorkerExecHandleResult> {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let gone = || error_result(-3, "sandbox not found");
        if state.shutdown || state.self_fenced || state.lease_expired(Instant::now()) {
            return Err(error_result(-116, "stale worker lease"));
        }
        let entry = state.sandboxes.get(&self.job_id).ok_or_else(gone)?;
        if entry.record.epoch != self.epoch {
            return Err(error_result(-116, "stale sandbox placement"));
        }
        if entry.record.runtime == JobRuntime::Bare {
            return Err(error_result(-95, "exec requires a sandbox"));
        }
        if !entry.control.can_exec() {
            return Err(gone());
        }
        Ok((
            entry.record.control_socket_path.clone(),
            Arc::clone(&entry.control),
        ))
    }

    pub(super) fn check(&self, shared: &WorkerShared) -> Result<(), WorkerExecHandleResult> {
        self.lookup(shared).map(|_| ())
    }
}

pub(super) fn error_result(code: i32, message: impl Into<String>) -> WorkerExecHandleResult {
    WorkerExecHandleResult::Error {
        code,
        message: message.into(),
    }
}

/// Handle one inbound [`WorkerExecHandleRequest`] on a worker `--listen` connection.
///
/// For unary ops (`Start`, `Poll`, `Output`, `Kill`), writes a single
/// [`WorkerMessage::ExecHandleResponse`]. For `Subscribe`, writes
/// [`WorkerExecHandleResult::Subscribed`] followed by zero or more
/// [`WorkerMessage::ExecStreamEvent`] frames until `Done` or disconnect.
pub(super) fn handle(
    shared: &WorkerShared,
    writer: &FrameWriter,
    correlation_id: u64,
    req: WorkerExecHandleRequest,
    authorized: bool,
) -> io::Result<()> {
    let job_id = req.job_id;
    if !authorized {
        return send_response(
            writer,
            correlation_id,
            job_id,
            error_result(-3, "sandbox not found"),
        );
    }

    let placement = Placement {
        job_id,
        epoch: req.epoch,
    };
    let (path, control) = match placement.lookup(shared) {
        Ok(v) => v,
        Err(err) => return send_response(writer, correlation_id, job_id, err),
    };

    shared.record_job_activity(job_id);
    let out = match req.op {
        WorkerExecHandleOp::Subscribe {
            exec_id,
            stdout_offset,
            stderr_offset,
        } => bridge::run_subscribe(
            shared,
            writer,
            correlation_id,
            placement,
            path,
            control,
            exec_id,
            stdout_offset,
            stderr_offset,
        ),
        op => {
            let result = bridge::run_unary(shared, placement, path, control, op);
            send_response(writer, correlation_id, job_id, result)
        }
    };
    shared.record_job_activity(job_id);
    out
}

pub(super) fn send_response(
    writer: &FrameWriter,
    correlation_id: u64,
    job_id: JobId,
    result: WorkerExecHandleResult,
) -> io::Result<()> {
    writer.send_with_version(
        PROTOCOL_VERSION,
        &WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse { job_id, result }),
        correlation_id,
    )
}
