//! Direct sandbox filesystem & watch proxy (`#2893`).
//!
//! Routes [`WorkerMessage::FsRequest`] from an authorized inbound `--listen` peer
//! over a dedicated per-request Unix socket connection to the sandbox's warden
//! control socket, keeping lease renewals and termination independent.

mod session;

#[cfg(test)]
mod tests;

use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    JobId, JobRuntime, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, WorkerFsOutcome,
    WorkerFsRequest, WorkerFsResponse, WorkerMessage,
};

use crate::supervisor::SandboxControl;
use crate::wire::FrameWriter;

use super::WorkerShared;
use super::inbound::ConnectionReader;

/// Client reader abstraction for bridging streaming FS frames from an inbound peer.
pub(super) trait FsClientReader: Read + Send {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl FsClientReader for ConnectionReader {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        ConnectionReader::set_read_timeout(self, timeout)
    }
}

#[derive(Copy, Clone)]
struct FsPlacement {
    job_id: JobId,
    epoch: PlacementEpoch,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
}

impl FsPlacement {
    fn lookup(
        &self,
        shared: &WorkerShared,
    ) -> Result<(PathBuf, Arc<SandboxControl>), (i32, String)> {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let gone = || (-3, "sandbox not found".to_owned());
        if self.lease_term != state.lease_term {
            return Err(gone());
        }
        if state.shutdown
            || state.self_fenced
            || state.lease_expired(Instant::now())
            || self.leader_term < state.highest_leader_term
        {
            return Err((-116, "stale worker lease or leader term".to_owned()));
        }
        let entry = state.sandboxes.get(&self.job_id).ok_or_else(gone)?;
        if entry.record.epoch != self.epoch {
            return Err((-116, "stale sandbox placement".to_owned()));
        }
        if entry.record.runtime == JobRuntime::Bare {
            return Err((-95, "filesystem proxy requires a sandbox".to_owned()));
        }
        if !entry.control.can_exec() {
            return Err(gone());
        }
        Ok((
            entry.record.control_socket_path.clone(),
            Arc::clone(&entry.control),
        ))
    }

    fn check(&self, shared: &WorkerShared) -> Result<(), (i32, String)> {
        self.lookup(shared).map(|_| ())
    }
}

pub(super) fn send_error(
    writer: &FrameWriter,
    job_id: JobId,
    correlation_id: u64,
    code: i32,
    message: impl Into<String>,
) {
    let resp = WorkerMessage::FsResponse(WorkerFsResponse {
        job_id,
        outcome: WorkerFsOutcome::Error {
            code,
            message: message.into(),
        },
    });
    let _ = writer.send_with_version(PROTOCOL_VERSION, &resp, correlation_id);
}

/// Handle one [`WorkerFsRequest`] from an inbound `--listen` peer on its own
/// dedicated warden control socket session.
pub(super) fn handle_fs_request(
    shared: &WorkerShared,
    req: WorkerFsRequest,
    authorized: bool,
    correlation_id: u64,
    writer: &FrameWriter,
    client_stream: ConnectionReader,
) {
    if !authorized {
        send_error(writer, req.job_id, correlation_id, -3, "sandbox not found");
        return;
    }

    let placement = FsPlacement {
        job_id: req.job_id,
        epoch: req.epoch,
        leader_term: req.leader_term,
        lease_term: req.lease_term,
    };
    let (control_socket_path, control) = match placement.lookup(shared) {
        Ok(v) => v,
        Err((code, message)) => {
            send_error(writer, req.job_id, correlation_id, code, message);
            return;
        }
    };

    shared.record_job_activity(req.job_id);
    let check_placement = || placement.check(shared);
    session::proxy_fs_session(
        &control_socket_path,
        req.job_id,
        req.request,
        correlation_id,
        writer,
        client_stream,
        &shared.shutdown,
        &check_placement,
        Some(&control),
    );
    shared.record_job_activity(req.job_id);
}
