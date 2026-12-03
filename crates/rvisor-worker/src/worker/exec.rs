//! Route a sandbox exec once over its own warden control session. Keeping this
//! off the supervisor socket leaves lease renewals and termination independent.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    EXEC_REQUEST_WINDOW_MS, JobId, JobRuntime, LeaderTerm, LeaseTerm,
    MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, PlacementEpoch, RequestId,
    WardenControlMessage as Msg, WardenExecResult, WorkerExecRequest,
};

use rvisor_warden_control::error_codes;

use super::WorkerShared;
use crate::supervisor::SandboxControl;
use crate::wire::{
    FrameRead, WardenFrameReader, write_warden_frame, write_warden_frame_with_version,
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const EXIT_OBSERVE_WAIT: Duration =
    crate::supervisor::EXIT_JOURNAL_GRACE_WAIT.saturating_add(Duration::from_millis(300));
const MAX_CONCURRENT_EXECS: usize = 8;
const MAX_CONCURRENT_EXECS_PER_JOB: usize = 4;

/// Maximum number of live exec request ids kept in the worker's replay cache.
pub const EXEC_REPLAY_CACHE_CAPACITY: usize = 65_536;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ExecReplayError {
    OutOfWindow,
    Duplicate,
    Busy,
}

type ReplayKey = (JobId, PlacementEpoch, RequestId);

/// Bounded replay cache keyed by `(job_id, epoch, request_id)`.
///
/// Entries expire only once `issued_unix_ms + window_ms < now_ms`, after which the
/// time-window check already refuses the frame. Live entries are never evicted.
/// Must travel with the lease term if a live worker upgrade ever keeps the lease term across a restart.
pub struct ExecReplayCache {
    capacity: usize,
    window_ms: u64,
    entries: HashMap<ReplayKey, u64>,
    expiry: BinaryHeap<Reverse<(u64, ReplayKey)>>,
}

impl ExecReplayCache {
    pub fn new() -> Self {
        Self::with_capacity_and_window(EXEC_REPLAY_CACHE_CAPACITY, EXEC_REQUEST_WINDOW_MS)
    }

    pub fn with_capacity_and_window(capacity: usize, window_ms: u64) -> Self {
        Self {
            capacity,
            window_ms,
            entries: HashMap::new(),
            expiry: BinaryHeap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn check_and_insert(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        request_id: RequestId,
        issued_unix_ms: u64,
        now_ms: u64,
    ) -> Result<(), ExecReplayError> {
        if now_ms.abs_diff(issued_unix_ms) > self.window_ms {
            return Err(ExecReplayError::OutOfWindow);
        }
        while let Some(&Reverse((expires_at, key))) = self.expiry.peek() {
            if expires_at >= now_ms {
                break;
            }
            self.expiry.pop();
            if self.entries.get(&key) == Some(&expires_at) {
                self.entries.remove(&key);
            }
        }
        let key = (job_id, epoch, request_id);
        if self.entries.contains_key(&key) {
            return Err(ExecReplayError::Duplicate);
        }
        if self.entries.len() >= self.capacity {
            return Err(ExecReplayError::Busy);
        }
        let expires_at = issued_unix_ms.saturating_add(self.window_ms);
        self.entries.insert(key, expires_at);
        self.expiry.push(Reverse((expires_at, key)));
        Ok(())
    }
}

impl Default for ExecReplayCache {
    fn default() -> Self {
        Self::new()
    }
}

fn failure(code: i32, message: impl Into<String>) -> WardenExecResult {
    WardenExecResult::Failed {
        code,
        message: message.into(),
    }
}

/// Control protocol errors use a separate namespace from guest errno.
fn control_errno(code: i32) -> i32 {
    match code {
        error_codes::TOO_MANY_CLIENTS | error_codes::COMMAND_QUEUE_FULL => -16,
        error_codes::READ_TIMEOUT => -110,
        error_codes::INVALID_STATE => -3,
        error_codes::UNEXPECTED_MESSAGE | error_codes::MALFORMED_FRAME => -95,
        error_codes::PAYLOAD_TOO_LARGE => -7,
        _ => -5,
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

fn classify_disconnect(
    check_placement: &impl Fn() -> Result<(), WardenExecResult>,
    control: &SandboxControl,
    fallback: WardenExecResult,
) -> WardenExecResult {
    if let Err(err) = check_placement() {
        return err;
    }
    if control.wait_exited(EXIT_OBSERVE_WAIT).is_some() {
        return failure(-3, "sandbox exited");
    }
    fallback
}

struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn take_slot(counter: &AtomicUsize, cap: usize) -> Option<Slot<'_>> {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < cap).then_some(n + 1)
        })
        .ok()?;
    Some(Slot(counter))
}

#[derive(Copy, Clone)]
struct Placement {
    job_id: JobId,
    epoch: PlacementEpoch,
    leader_term: LeaderTerm,
    lease_term: LeaseTerm,
}

impl Placement {
    fn lookup(
        &self,
        shared: &WorkerShared,
    ) -> Result<(PathBuf, Arc<SandboxControl>), WardenExecResult> {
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
        // A Vivid monitor answers for itself: one started without its agent refuses.
        if entry.record.runtime == JobRuntime::Bare {
            return Err(failure(-95, "exec requires a sandbox"));
        }
        if !entry.control.can_exec() {
            return Err(gone());
        }
        Ok((
            entry.record.control_socket_path.clone(),
            Arc::clone(&entry.control),
        ))
    }

    fn check(&self, shared: &WorkerShared) -> Result<(), WardenExecResult> {
        self.lookup(shared).map(|_| ())
    }
}

pub(super) fn run(
    shared: &WorkerShared,
    req: WorkerExecRequest,
    authorized: bool,
) -> WardenExecResult {
    run_at(shared, req, authorized, super::now_unix_ms())
}

pub(super) fn run_at(
    shared: &WorkerShared,
    req: WorkerExecRequest,
    authorized: bool,
    now_ms: u64,
) -> WardenExecResult {
    if !authorized {
        return failure(-3, "sandbox not found");
    }
    if now_ms.abs_diff(req.issued_unix_ms) > EXEC_REQUEST_WINDOW_MS {
        eprintln!(
            "rvisor-worker: exec rejected for {:?}: issued_unix_ms={} outside {}ms window of now_ms={}",
            req.job_id, req.issued_unix_ms, EXEC_REQUEST_WINDOW_MS, now_ms
        );
        return failure(-74, "exec request outside the accepted time window");
    }
    let placement = Placement {
        job_id: req.job_id,
        epoch: req.epoch,
        leader_term: req.leader_term,
        lease_term: req.lease_term,
    };
    let (path, control) = match placement.lookup(shared) {
        Ok(v) => v,
        Err(err) => return err,
    };
    let replay = shared
        .exec_replay
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .check_and_insert(
            req.job_id,
            req.epoch,
            req.request_id,
            req.issued_unix_ms,
            now_ms,
        );
    match replay {
        Ok(()) => {}
        Err(ExecReplayError::OutOfWindow) => {
            eprintln!(
                "rvisor-worker: exec rejected for {:?}: issued_unix_ms={} outside {}ms window of now_ms={}",
                req.job_id, req.issued_unix_ms, EXEC_REQUEST_WINDOW_MS, now_ms
            );
            return failure(-74, "exec request outside the accepted time window");
        }
        Err(ExecReplayError::Duplicate) => {
            eprintln!(
                "rvisor-worker: exec rejected for {:?}: duplicate request_id",
                req.job_id
            );
            return failure(-74, "duplicate exec request");
        }
        Err(ExecReplayError::Busy) => {
            return failure(-16, "too many recent sandbox execs");
        }
    }
    execute(shared, req, placement, path, control).unwrap_or_else(|err| err)
}

fn execute(
    shared: &WorkerShared,
    req: WorkerExecRequest,
    placement: Placement,
    path: PathBuf,
    control: Arc<SandboxControl>,
) -> Result<WardenExecResult, WardenExecResult> {
    let _job_slot = take_slot(control.in_flight_execs(), MAX_CONCURRENT_EXECS_PER_JOB)
        .ok_or_else(|| failure(-16, "too many concurrent execs for this sandbox"))?;
    let _worker_slot = take_slot(&shared.in_flight_execs, MAX_CONCURRENT_EXECS)
        .ok_or_else(|| failure(-16, "too many concurrent sandbox execs"))?;
    let check_placement = || placement.check(shared);

    let mut stream = crate::net::connect_by(&path, Instant::now() + CONTROL_TIMEOUT)
        .map_err(|err| classify_disconnect(&check_placement, &control, transport_error(err)))?;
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
    write_warden_frame(&mut stream, &hello, 1)
        .map_err(|err| classify_disconnect(&check_placement, &control, transport_error(err)))?;
    let hello_reply = response(
        &mut reader,
        &mut stream,
        1,
        CONTROL_TIMEOUT,
        &check_placement,
        &control,
    )?;
    let Msg::HelloAck {
        negotiated_protocol_version: version,
    } = hello_reply
    else {
        return Err(failure(-95, "warden does not support exec negotiation"));
    };
    if version != PROTOCOL_VERSION {
        return Err(failure(-95, "warden does not support exec"));
    }
    check_placement()?;
    let timeout = Duration::from_millis(req.exec.timeout_ms).saturating_add(CONTROL_TIMEOUT);
    write_warden_frame_with_version(&mut stream, version, &Msg::Exec(req.exec), 2)
        .map_err(|err| classify_disconnect(&check_placement, &control, transport_error(err)))?;
    match response(
        &mut reader,
        &mut stream,
        2,
        timeout,
        &check_placement,
        &control,
    )? {
        Msg::ExecResult(result) => Ok(result),
        _ => Err(failure(-5, "unexpected warden exec reply")),
    }
}

fn response(
    reader: &mut WardenFrameReader,
    stream: &mut UnixStream,
    correlation: u64,
    timeout: Duration,
    check_placement: &impl Fn() -> Result<(), WardenExecResult>,
    control: &SandboxControl,
) -> Result<Msg, WardenExecResult> {
    let started = Instant::now();
    loop {
        if started.elapsed() >= timeout {
            return Err(failure(-110, "warden exec control timed out"));
        }
        let read = match reader.read_next(stream) {
            Ok(frame) => frame,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(transport_error(err));
            }
            Err(err) => {
                return Err(classify_disconnect(
                    check_placement,
                    control,
                    transport_error(err),
                ));
            }
        };
        match read {
            FrameRead::Eof => {
                return Err(classify_disconnect(
                    check_placement,
                    control,
                    failure(-5, "warden disconnected during exec"),
                ));
            }
            FrameRead::Timeout => check_placement()?,
            FrameRead::Frame(_, Msg::Exited(_)) => return Err(failure(-3, "sandbox exited")),
            FrameRead::Frame(_, Msg::Ready) => continue,
            FrameRead::Frame(hdr, Msg::Error { code, message })
                if hdr.correlation_id == correlation || hdr.correlation_id == 0 =>
            {
                return Err(failure(control_errno(code), message));
            }
            FrameRead::Frame(hdr, msg) if hdr.correlation_id == correlation => return Ok(msg),
            FrameRead::Frame(_, _) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_command_queue_is_busy_like_a_full_client_table() {
        assert_eq!(control_errno(error_codes::COMMAND_QUEUE_FULL), -16);
        assert_eq!(control_errno(error_codes::TOO_MANY_CLIENTS), -16);
        assert_eq!(control_errno(error_codes::INVALID_STATE), -3);
    }
}
