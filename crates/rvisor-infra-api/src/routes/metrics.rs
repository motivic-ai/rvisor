//! `GET /v1/sandboxes/{job_id}/metrics` reading the hosting worker's bounded `job_series`
//! (`#1543`, `#1727`).

use std::time::Duration;

use rvisor_protocol::{
    Attempt, JobId, WorkerJobSeriesPoint, WorkerJobSeriesRequest, WorkerJobSeriesStatus,
};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonNumber, JsonObject, JsonValue};
use crate::routes::{ApiState, backend_unavailable_response, parse_job_id};
use crate::tenancy::AuthIdentity;
use crate::worker_rpc;

const METRICS_RPC_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn handle_get_sandbox_metrics(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::method_not_allowed(true, "GET, HEAD", "use GET");
    }

    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg),
    };

    let from_unix_ms = match parse_opt_u64_query(req, "from_unix_ms") {
        Ok(v) => v.unwrap_or(0),
        Err(resp) => return resp,
    };
    let to_unix_ms = match parse_opt_u64_query(req, "to_unix_ms") {
        Ok(v) => v.unwrap_or(u64::MAX),
        Err(resp) => return resp,
    };
    if from_unix_ms > to_unix_ms {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "`from_unix_ms` must be <= `to_unix_ms`",
        );
    }

    let requested_attempt = match req.query_param("attempt") {
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(v) if v > 0 => Some(v),
            _ => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`attempt` must be a positive 32-bit unsigned integer",
                );
            }
        },
        None => None,
    };

    let loc = match state.backend.job_location(job_id) {
        Ok(loc) => loc,
        Err(err) => return backend_unavailable_response(&err, true),
    };
    let Some(create) = loc.create_request.filter(|_| loc.found) else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {job_id} not found"),
        );
    };
    if let AuthIdentity::Tenant(tid) = auth
        && create.tenant_id != tid
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {job_id} not found"),
        );
    }

    let (Some(placement), Some(worker)) = (loc.placement, loc.worker) else {
        return metrics_json_response(
            job_id,
            requested_attempt.unwrap_or(0),
            "not_placed",
            0,
            false,
            create.cpu_millis,
            create.memory_mib,
            &[],
        );
    };

    let target_attempt = requested_attempt.unwrap_or(placement.attempt.0);
    let rpc_req = WorkerJobSeriesRequest {
        lease_term: worker.lease_term,
        job_id,
        attempt: Attempt(target_attempt),
        t0_unix_ms: from_unix_ms,
        t1_unix_ms: to_unix_ms,
        auth: [0; 32],
    };

    let resp = match worker_rpc::read_job_series(
        &worker.listen_addr,
        rpc_req,
        METRICS_RPC_TIMEOUT,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    ) {
        Ok(resp) => resp,
        Err(err) => {
            return HttpResponse::error(
                true,
                503,
                "Service Unavailable",
                "worker_unavailable",
                &format!("failed to read sandbox metrics from worker: {err}"),
            );
        }
    };

    match resp.status {
        WorkerJobSeriesStatus::Points => metrics_json_response(
            job_id,
            resp.attempt.0,
            "points",
            resp.interval_ms,
            resp.peaks_sampled,
            create.cpu_millis,
            create.memory_mib,
            &resp.points,
        ),
        WorkerJobSeriesStatus::NeverSampled => metrics_json_response(
            job_id,
            resp.attempt.0,
            "never_sampled",
            0,
            false,
            create.cpu_millis,
            create.memory_mib,
            &[],
        ),
        WorkerJobSeriesStatus::Expired => metrics_json_response(
            job_id,
            resp.attempt.0,
            "expired",
            0,
            false,
            create.cpu_millis,
            create.memory_mib,
            &[],
        ),
        WorkerJobSeriesStatus::RuntimeHasNoCgroup => metrics_json_response(
            job_id,
            resp.attempt.0,
            "runtime_has_no_cgroup",
            0,
            false,
            create.cpu_millis,
            create.memory_mib,
            &[],
        ),
        WorkerJobSeriesStatus::Unauthorized => HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "worker_unauthorized",
            "worker rejected metrics request (stale lease term or peer auth)",
        ),
    }
}

fn parse_opt_u64_query(req: &HttpRequest, name: &str) -> Result<Option<u64>, HttpResponse> {
    let Some(raw) = req.query_param(name) else {
        return Ok(None);
    };
    raw.trim().parse::<u64>().map(Some).map_err(|_| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("`{name}` must be an unsigned 64-bit integer"),
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn metrics_json_response(
    job_id: JobId,
    attempt: u32,
    status: &str,
    interval_ms: u64,
    peaks_sampled: bool,
    allocated_cpu_millis: u32,
    allocated_memory_mib: u32,
    points: &[WorkerJobSeriesPoint],
) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("job_id".into(), JsonValue::String(job_id.to_string()));
    obj.insert(
        "attempt".into(),
        JsonValue::Number(JsonNumber::Uint(u64::from(attempt))),
    );
    obj.insert("status".into(), JsonValue::String(status.to_owned()));
    obj.insert(
        "interval_ms".into(),
        JsonValue::Number(JsonNumber::Uint(interval_ms)),
    );
    obj.insert("peaks_sampled".into(), JsonValue::Bool(peaks_sampled));
    obj.insert(
        "allocated_cpu_millis".into(),
        JsonValue::Number(JsonNumber::Uint(u64::from(allocated_cpu_millis))),
    );
    obj.insert(
        "allocated_memory_mib".into(),
        JsonValue::Number(JsonNumber::Uint(u64::from(allocated_memory_mib))),
    );
    let json_points = points
        .iter()
        .map(|pt| {
            let mut p = JsonObject::new();
            p.insert(
                "t_unix_ms".into(),
                JsonValue::Number(JsonNumber::Uint(pt.t_unix_ms)),
            );
            p.insert(
                "cpu_usec_total".into(),
                JsonValue::Number(JsonNumber::Uint(pt.cpu_usec_total)),
            );
            p.insert(
                "memory_bytes".into(),
                JsonValue::Number(JsonNumber::Uint(pt.memory_bytes)),
            );
            p.insert(
                "memory_peak_bytes".into(),
                JsonValue::Number(JsonNumber::Uint(pt.memory_peak_bytes)),
            );
            JsonValue::Object(p)
        })
        .collect();
    obj.insert("points".into(), JsonValue::Array(json_points));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

#[cfg(test)]
#[path = "metrics_test.rs"]
mod tests;
