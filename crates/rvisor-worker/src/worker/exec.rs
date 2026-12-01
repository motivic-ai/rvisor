//! Route a sandbox exec once over its own warden control session. Keeping this
//! off the supervisor socket leaves lease renewals and termination independent.
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    EXEC_PROTOCOL_VERSION, JobId, JobRuntime, LeaderTerm, LeaseTerm,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PlacementEpoch, WardenControlMessage as Msg,
    WardenExecResult, WorkerExecRequest,
};

use rvisor_warden_control::error_codes;

use super::WorkerShared;
use crate::wire::{
    FrameRead, WardenFrameReader, write_warden_frame, write_warden_frame_with_version,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_CONCURRENT_EXECS: usize = 8;

fn failure(code: i32, message: impl Into<String>) -> WardenExecResult {
    WardenExecResult::Failed {
        code,
        message: message.into(),
    }
}

fn transport_error(err: io::Error) -> WardenExecResult {
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            failure(-110, "warden exec control timed out")
        }
        _ => failure(-5, format!("warden exec control: {err}")),
    }
}

struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

#[derive(Copy, Clone)]
struct Placement {
    job_id: JobId,
    epoch: PlacementEpoch,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
}

impl Placement {
    fn with_socket<T>(
        &self,
        shared: &WorkerShared,
        f: impl FnOnce(&Path) -> T,
    ) -> Result<T, WardenExecResult> {
        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let gone = || failure(-3, "sandbox not found");
        if self.lease_term != state.lease_term {
            return Err(gone());
        }
        if state.shutdown
            || state.self_fenced
            || state.lease_expired(Instant::now())
            || self.leader_term < state.highest_leader_term
        {
            return Err(failure(-116, "stale worker lease or leader term"));
        }
        let entry = state.sandboxes.get(&self.job_id).ok_or_else(gone)?;
        if entry.record.epoch != self.epoch {
            return Err(failure(-116, "stale sandbox placement"));
        }
        if entry.record.runtime != JobRuntime::Rvisor {
            return Err(failure(-95, "exec requires an rvisor sandbox"));
        }
        if !entry.control.can_exec() {
            return Err(gone());
        }
        Ok(f(&entry.record.control_socket_path))
    }
}

pub(super) fn run(
    shared: &WorkerShared,
    req: WorkerExecRequest,
    authorized: bool,
) -> WardenExecResult {
    if !authorized {
        return failure(-3, "sandbox not found");
    }
    execute(shared, req).unwrap_or_else(|err| err)
}

fn execute(
    shared: &WorkerShared,
    req: WorkerExecRequest,
) -> Result<WardenExecResult, WardenExecResult> {
    let placement = Placement {
        job_id: req.job_id,
        epoch: req.epoch,
        leader_term: req.leader_term,
        lease_term: req.lease_term,
    };
    let path = placement.with_socket(shared, Path::to_path_buf)?;
    shared
        .in_flight_execs
        .try_update(Ordering::Acquire, Ordering::Relaxed, |n| {
            (n < MAX_CONCURRENT_EXECS).then_some(n + 1)
        })
        .map_err(|_| failure(-16, "too many concurrent sandbox execs"))?;
    let _slot = Slot(&shared.in_flight_execs);

    let mut stream =
        crate::net::connect_by(&path, Instant::now() + CONTROL_TIMEOUT).map_err(transport_error)?;
    stream
        .set_write_timeout(Some(CONTROL_TIMEOUT))
        .map_err(transport_error)?;
    stream
        .set_read_timeout(Some(POLL_INTERVAL))
        .map_err(transport_error)?;
    let mut reader = WardenFrameReader::new();
    let hello = Msg::Hello {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
    };
    write_warden_frame(&mut stream, &hello, 1).map_err(transport_error)?;
    let check_placement = || placement.with_socket(shared, |_| ());
    let hello_reply = response(
        &mut reader,
        &mut stream,
        1,
        Some(CONTROL_TIMEOUT),
        check_placement,
    )?;
    let Msg::HelloAck {
        negotiated_protocol_version: version,
    } = hello_reply
    else {
        return Err(failure(-95, "warden does not support exec negotiation"));
    };
    if !(EXEC_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version) {
        return Err(failure(-95, "warden does not support exec"));
    }
    check_placement()?;
    let timeout = req
        .exec
        .timeout_ms
        .map(|ms| Duration::from_millis(ms).saturating_add(CONTROL_TIMEOUT));
    write_warden_frame_with_version(&mut stream, version, &Msg::Exec(req.exec), 2)
        .map_err(transport_error)?;
    match response(&mut reader, &mut stream, 2, timeout, check_placement)? {
        Msg::ExecResult(result) => Ok(result),
        _ => Err(failure(-5, "unexpected warden exec reply")),
    }
}

fn response(
    reader: &mut WardenFrameReader,
    stream: &mut UnixStream,
    correlation: u64,
    timeout: Option<Duration>,
    check_placement: impl Fn() -> Result<(), WardenExecResult>,
) -> Result<Msg, WardenExecResult> {
    let started = Instant::now();
    loop {
        if timeout.is_some_and(|limit| started.elapsed() >= limit) {
            return Err(failure(-110, "warden exec control timed out"));
        }
        match reader.read_next(stream).map_err(transport_error)? {
            FrameRead::Eof => return Err(failure(-5, "warden disconnected during exec")),
            FrameRead::Timeout => check_placement()?,
            FrameRead::Frame(_, Msg::Exited(_)) => return Err(failure(-3, "sandbox exited")),
            FrameRead::Frame(_, Msg::Ready) => continue,
            FrameRead::Frame(hdr, Msg::Error { code, message })
                if hdr.correlation_id == correlation || hdr.correlation_id == 0 =>
            {
                // Control protocol errors use a separate namespace from guest errno.
                let errno = match code {
                    error_codes::TOO_MANY_CLIENTS => -16,
                    error_codes::READ_TIMEOUT => -110,
                    error_codes::INVALID_STATE => -3,
                    error_codes::UNEXPECTED_MESSAGE | error_codes::MALFORMED_FRAME => -95,
                    error_codes::PAYLOAD_TOO_LARGE => -7,
                    _ => -5,
                };
                return Err(failure(errno, message));
            }
            FrameRead::Frame(hdr, msg) if hdr.correlation_id == correlation => return Ok(msg),
            FrameRead::Frame(_, _) => continue,
        }
    }
}
