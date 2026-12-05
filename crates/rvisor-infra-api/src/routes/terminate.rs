use std::time::Instant;

use rvisor_infra_log::{ExitOutcome, JobState};
use rvisor_protocol::{
    ExitReason, ExitRecord, JobId, PlacementEpoch, PlacementRecord, TerminateStatus,
};

use crate::backend::BackendError;
use crate::http::{HttpRequest, HttpResponse};
use crate::json::parse_json;
use crate::tenancy::AuthIdentity;

use super::attach_query::{
    TerminateDeliveryOutcome, deliver_terminate_to_worker, terminate_ok_response,
    wait_for_placement_for_terminate,
};
use super::create_parse::get_non_null;
use super::parse_helpers::{deleted_response, now_unix_ms, parse_job_id};
use super::view::backend_unavailable_response;
use super::{ApiState, DEFAULT_TERMINATE_GRACE_MS, TERMINATE_NOT_FOUND_RETRY_MS};

fn parse_terminate_grace_ms(req: &HttpRequest) -> Result<u32, String> {
    let body_str = std::str::from_utf8(&req.body)
        .map_err(|_| "request body must be valid UTF-8".to_owned())?
        .trim();
    if body_str.is_empty() {
        return Ok(DEFAULT_TERMINATE_GRACE_MS);
    }

    let val = parse_json(body_str).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "terminate body must be a JSON object".to_owned())?;
    for key in obj.keys() {
        if key != "grace_ms" {
            return Err(format!("unknown terminate field `{key}`"));
        }
    }
    if let Some(v) = get_non_null(obj, "grace_ms") {
        let ms = v
            .as_u64()
            .ok_or_else(|| "`grace_ms` must be a non-negative integer".to_owned())?;
        return Ok(u32::try_from(ms).unwrap_or(u32::MAX));
    }
    Ok(DEFAULT_TERMINATE_GRACE_MS)
}

pub(crate) struct TerminateOpSuccess {
    pub(crate) status: TerminateStatus,
    pub(crate) exit_code: i32,
}

#[derive(Debug)]
pub(crate) enum TerminateOpError {
    NotFound,
    JobNotPlaced,
    WorkerNotFound(String),
    WorkerJobNotFound,
    StaleTerm,
    WorkerUnreachable(String),
    BackendUnavailable(BackendError),
    DeadlineExceeded,
}

pub(super) fn handle_terminate(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };

    let grace_ms = match parse_terminate_grace_ms(req) {
        Ok(ms) => ms,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    match execute_terminate(job_id, grace_ms, auth, state, None) {
        Ok(success) => {
            state.bucket_mounts.remove(job_id);
            let status_str = match success.status {
                TerminateStatus::Delivered => "delivered",
                TerminateStatus::AlreadyExited => "already_exited",
                TerminateStatus::NotFound | TerminateStatus::StaleTerm => "delivered",
            };
            terminate_ok_response(job_id, status_str)
        }
        Err(err) => terminate_error_response(err, job_id, true),
    }
}

pub(super) fn handle_delete_sandbox(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };

    let grace_ms = match parse_terminate_grace_ms(req) {
        Ok(ms) => ms,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    match execute_terminate(job_id, grace_ms, auth, state, None) {
        Ok(_) => {
            state.bucket_mounts.remove(job_id);
            deleted_response(&job_id.to_string())
        }
        Err(err) => terminate_error_response(err, job_id, true),
    }
}

pub(crate) fn terminate_error_response(
    err: TerminateOpError,
    job_id: JobId,
    wants_json: bool,
) -> HttpResponse {
    match err {
        TerminateOpError::NotFound => HttpResponse::error(
            wants_json,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        ),
        TerminateOpError::JobNotPlaced | TerminateOpError::DeadlineExceeded => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "job_not_placed",
            "sandbox has not been placed on a worker yet",
        ),
        TerminateOpError::WorkerNotFound(msg) => HttpResponse::error(
            wants_json,
            503,
            "Service Unavailable",
            "worker_not_found",
            &msg,
        ),
        TerminateOpError::WorkerJobNotFound => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "worker_job_not_found",
            "hosting worker reported sandbox not found",
        ),
        TerminateOpError::StaleTerm => HttpResponse::error(
            wants_json,
            409,
            "Conflict",
            "stale_term",
            "worker rejected terminate due to stale leader_term, lease_term, or placement epoch",
        ),
        TerminateOpError::WorkerUnreachable(_) => HttpResponse::error(
            wants_json,
            502,
            "Bad Gateway",
            "worker_unreachable",
            "hosting worker is unreachable",
        ),
        TerminateOpError::BackendUnavailable(err) => backend_unavailable_response(&err, wants_json),
    }
}

/// Shared terminate workflow used by both HTTP `POST /v1/sandboxes/<id>/terminate`
/// and `RVRP` `METHOD_TERMINATE_SANDBOX`.
///
/// Enforces fail-closed tenant ownership, waits for placement up to
/// `min(state.terminate_wait_timeout, remaining_deadline)`, delivers direct
/// `WorkerMessage::TerminateRequest` to the hosting worker (with race-guard retry
/// if the worker has not yet processed `SpawnBatch`), and returns the authoritative
/// [`TerminateStatus`] and terminal `exit_code`.
pub(crate) fn execute_terminate(
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    let res = execute_terminate_inner(job_id, grace_ms, auth, state, deadline_at, None);
    if res.is_ok() {
        state.idle_tracker.unregister(job_id);
    }
    res
}

/// Like [`execute_terminate`], but skips terminating if the job's current
/// placement epoch no longer matches `expected_epoch` (e.g., `kill_on_close`
/// after a job has moved to a newer placement).
pub(crate) fn execute_terminate_at_epoch(
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
    expected_epoch: PlacementEpoch,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    execute_terminate_inner(
        job_id,
        grace_ms,
        auth,
        state,
        deadline_at,
        Some(expected_epoch),
    )
}

fn execute_terminate_inner(
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
    expected_epoch: Option<PlacementEpoch>,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    if deadline_at.is_some_and(|d| Instant::now() >= d) {
        return Err(TerminateOpError::DeadlineExceeded);
    }

    let initial = state
        .backend
        .query_job(job_id)
        .map_err(TerminateOpError::BackendUnavailable)?;

    if !initial.found {
        return Err(TerminateOpError::NotFound);
    }

    if let AuthIdentity::Tenant(auth_tid) = auth
        && initial
            .create_request
            .is_none_or(|r| r.tenant_id != auth_tid)
    {
        return Err(TerminateOpError::NotFound);
    }

    let call = TerminateCall {
        job_id,
        grace_ms,
        auth,
        state,
        deadline_at,
        expected_epoch,
    };
    if initial.state == JobState::Exited {
        return call.already_exited(initial.exit);
    }

    let (placement, was_running) = if let Some(p) = initial.placement {
        (p, initial.state == JobState::Running || initial.ready)
    } else {
        match wait_for_placement_for_terminate(job_id, state, deadline_at)
            .map_err(TerminateOpError::BackendUnavailable)?
        {
            TerminateWait::Placed(p, ready) => (p, ready),
            TerminateWait::AlreadyExited(exit) => {
                return Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: exit.map_or(0, |e| e.exit_code),
                });
            }
            TerminateWait::NotFound => return Err(TerminateOpError::NotFound),
            TerminateWait::TimedOut => return Err(TerminateOpError::JobNotPlaced),
            TerminateWait::DeadlineExceeded => return Err(TerminateOpError::DeadlineExceeded),
        }
    };

    if expected_epoch.is_some_and(|expected| placement.epoch != expected) {
        return Ok(TerminateOpSuccess {
            status: TerminateStatus::AlreadyExited,
            exit_code: 0,
        });
    }

    let outcome = deliver_terminate_to_worker(job_id, placement, grace_ms, state, deadline_at);
    if let TerminateDeliveryOutcome::WorkerNotFound = outcome
        && !was_running
    {
        // Race guard: the scheduler committed PlacementRecord in the log moments
        // before SpawnBatch reached the worker. Wait briefly for readiness/exit
        // and retry once with the refreshed placement.
        let base_retry_ms =
            (state.terminate_wait_timeout.as_millis() as u64).min(TERMINATE_NOT_FOUND_RETRY_MS);
        let retry_wait_ms = match deadline_at {
            Some(d) => {
                let rem = d.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(TerminateOpError::DeadlineExceeded);
                }
                base_retry_ms.min(u64::try_from(rem.as_millis()).unwrap_or(u64::MAX))
            }
            None => base_retry_ms,
        };
        let st = state
            .backend
            .wait_ready(job_id, retry_wait_ms, &state.stop)
            .map_err(TerminateOpError::BackendUnavailable)?;
        if st.state == JobState::Exited {
            return call.already_exited(st.exit);
        }
        if let Some(refreshed) = st.placement {
            if expected_epoch.is_some_and(|expected| refreshed.epoch != expected) {
                return Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: 0,
                });
            }
            let retried =
                deliver_terminate_to_worker(job_id, refreshed, grace_ms, state, deadline_at);
            return call.finalize(retried);
        }
    }

    call.finalize(outcome)
}

#[derive(Copy, Clone)]
struct TerminateCall<'a> {
    job_id: JobId,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &'a ApiState,
    deadline_at: Option<Instant>,
    expected_epoch: Option<PlacementEpoch>,
}

impl TerminateCall<'_> {
    /// The job is seen exited: a stop (also one that raced this terminate) is cancelled so it
    /// cannot be resumed, any other exit is already terminal. An epoch-fenced terminate
    /// (`kill_on_close`) never cancels a `Moved` exit because the placement it was attached to
    /// has already ended (stopped or in-flight move to a newer epoch).
    fn already_exited(
        self,
        exit: Option<ExitRecord>,
    ) -> Result<TerminateOpSuccess, TerminateOpError> {
        if self.expected_epoch.is_some() {
            return Ok(TerminateOpSuccess {
                status: TerminateStatus::AlreadyExited,
                exit_code: exit.map_or(0, |e| e.exit_code),
            });
        }
        match exit.filter(|e| e.reason == ExitReason::Moved) {
            Some(stop) => cancel_stopped(
                self.job_id,
                stop,
                self.grace_ms,
                self.auth,
                self.state,
                self.deadline_at,
            ),
            None => Ok(TerminateOpSuccess {
                status: TerminateStatus::AlreadyExited,
                exit_code: exit.map_or(0, |e| e.exit_code),
            }),
        }
    }

    fn finalize(
        self,
        outcome: TerminateDeliveryOutcome,
    ) -> Result<TerminateOpSuccess, TerminateOpError> {
        let exited = || {
            self.state
                .backend
                .query_job(self.job_id)
                .ok()
                .filter(|q| q.found && q.state == JobState::Exited)
        };
        match outcome {
            TerminateDeliveryOutcome::Done(Ok(TerminateOpSuccess {
                status: TerminateStatus::AlreadyExited,
                ..
            })) => match exited() {
                Some(q) => self.already_exited(q.exit),
                None => Ok(TerminateOpSuccess {
                    status: TerminateStatus::AlreadyExited,
                    exit_code: 0,
                }),
            },
            TerminateDeliveryOutcome::Done(res) => res,
            TerminateDeliveryOutcome::WorkerNotFound => match exited() {
                Some(q) => self.already_exited(q.exit),
                None => Err(TerminateOpError::WorkerJobNotFound),
            },
        }
    }
}

/// Cancel a stopped job: no warden is left, so a terminal `Killed` exit for the stopped
/// placement is committed directly and the job will not be resumed for it. A resume that
/// won the race makes the exit stale; the job is then live and terminated as usual.
fn cancel_stopped(
    job_id: JobId,
    stop: ExitRecord,
    grace_ms: u32,
    auth: AuthIdentity,
    state: &ApiState,
    deadline_at: Option<Instant>,
) -> Result<TerminateOpSuccess, TerminateOpError> {
    let cancel = ExitRecord {
        reason: ExitReason::Killed,
        exited_at_unix_ms: now_unix_ms(),
        ..stop
    };
    match state
        .backend
        .append_exit(cancel)
        .map_err(TerminateOpError::BackendUnavailable)?
    {
        Ok(ExitOutcome::Recorded { .. }) => Ok(TerminateOpSuccess {
            status: TerminateStatus::Delivered,
            exit_code: cancel.exit_code,
        }),
        Ok(ExitOutcome::Deduplicated { record, .. }) => Ok(TerminateOpSuccess {
            status: TerminateStatus::AlreadyExited,
            exit_code: record.exit_code,
        }),
        Ok(ExitOutcome::NonTerminalMoved { .. }) => Err(TerminateOpError::StaleTerm),
        Err(msg) if msg.starts_with("stale exit") => {
            let now = state
                .backend
                .query_job(job_id)
                .map_err(TerminateOpError::BackendUnavailable)?;
            if now.state == JobState::Exited {
                return Err(TerminateOpError::StaleTerm);
            }
            execute_terminate(job_id, grace_ms, auth, state, deadline_at)
        }
        Err(msg) => Err(TerminateOpError::BackendUnavailable(BackendError::new(msg))),
    }
}

pub(crate) enum TerminateWait {
    Placed(PlacementRecord, bool),
    AlreadyExited(Option<ExitRecord>),
    NotFound,
    TimedOut,
    DeadlineExceeded,
}
