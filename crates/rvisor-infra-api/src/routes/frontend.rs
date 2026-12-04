use rvisor_infra_log::JobState;
use rvisor_infra_log::rpc::JobSummary;

use crate::cursor::{
    CursorScope, CursorToken, DEFAULT_PAGE_LIMIT, NextCursor, PageMode, paginate_jobs, parse_limit,
    parse_state_filter,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::tenancy::AuthIdentity;

use super::ApiState;
use super::parse_helpers::parse_job_id;
use super::tenants::{quota_snapshot_to_json, reconcile_all_shards};
use super::view::{
    SandboxView, backend_unavailable_response, job_summary_to_json,
    membership_unavailable_response, membership_worker_to_json, worker_summary_to_json,
};

/// Dispatch read-only `/v1/frontend/*` requests.
///
/// Guarantees:
/// - ALWAYS returns `Content-Type: application/json` regardless of `Accept`.
/// - Strictly read-only: rejects every non-`GET`/`HEAD` method with `405 Method Not Allowed`.
pub(crate) fn dispatch_frontend(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "/v1/frontend/* is read-only; use GET",
        )
        .with_header("Allow", "GET, HEAD");
    }

    if req.path == "/v1/frontend/sandboxes" {
        return handle_frontend_list_sandboxes(req, auth, state);
    }
    if let Some(id_str) = req.path.strip_prefix("/v1/frontend/sandboxes/") {
        if id_str.is_empty() || id_str.contains('/') {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        return handle_frontend_get_sandbox(id_str, auth, state);
    }
    if req.path == "/v1/frontend/workers" {
        if matches!(auth, AuthIdentity::Tenant(_)) {
            return HttpResponse::error(
                true,
                403,
                "Forbidden",
                "forbidden",
                "tenant API keys cannot list cluster workers",
            );
        }
        return handle_frontend_list_workers(state);
    }
    if req.path == "/v1/frontend/quotas" {
        return handle_frontend_quotas(req, auth, state);
    }

    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        "unknown frontend route",
    )
}

/// List sandboxes on the read-only frontend surface, with optional cursor/watermark pagination.
///
/// Without `limit`, `cursor`, or `after`, returns the legacy envelope (`sandboxes` and `summary`);
/// an optional `state` parameter still filters `sandboxes` and `summary` counts only the filtered
/// set.
///
/// A job is listed by its state when its page is read. With a `state` filter a job that changes
/// state mid-walk may be missed or repeated; only the unfiltered walk is exact.
fn handle_frontend_list_sandboxes(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let state_filter = match req.query_param("state") {
        Some(raw) => match parse_state_filter(raw) {
            Ok(st) => Some(st),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => None,
    };

    let limit_param = req.query_param("limit");
    let cursor_param = req.query_param("cursor");
    let after_param = req.query_param("after");
    let paginated = limit_param.is_some() || cursor_param.is_some() || after_param.is_some();

    if !paginated {
        let mut jobs = match state.backend.list_jobs() {
            Ok(j) => j,
            Err(err) => return backend_unavailable_response(&err, true),
        };
        if let AuthIdentity::Tenant(tid) = auth {
            jobs.retain(|j| j.tenant_id == tid);
        }
        if let Some(st) = state_filter {
            jobs.retain(|j| st.matches(j.state, j.exit_reason));
        }

        let mut pending = 0u64;
        let mut placed = 0u64;
        let mut running = 0u64;
        let mut exited = 0u64;
        let mut items = Vec::with_capacity(jobs.len());
        for job in &jobs {
            match job.state {
                JobState::Pending => pending += 1,
                JobState::Placed => placed += 1,
                JobState::Running => running += 1,
                JobState::Exited => exited += 1,
            }
            items.push(frontend_sandbox_to_json(job));
        }

        let mut summary = JsonObject::new();
        summary.insert("total".into(), JsonValue::from(jobs.len() as u64));
        summary.insert("pending".into(), JsonValue::from(pending));
        summary.insert("placed".into(), JsonValue::from(placed));
        summary.insert("running".into(), JsonValue::from(running));
        summary.insert("exited".into(), JsonValue::from(exited));
        summary.insert(
            "shard_count".into(),
            JsonValue::from(u64::from(state.backend.shard_count())),
        );

        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
        obj.insert("sandboxes".into(), JsonValue::Array(items));
        obj.insert("summary".into(), JsonValue::Object(summary));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }

    if cursor_param.is_some() && after_param.is_some() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            "cannot specify both `cursor` and `after`",
        );
    }

    let limit = match limit_param {
        Some(raw) => match parse_limit(raw) {
            Ok(n) => n,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        },
        None => DEFAULT_PAGE_LIMIT,
    };

    let scope = CursorScope::from(auth);
    let mode = if let Some(raw) = cursor_param {
        match CursorToken::decode_backward(raw, scope, state_filter) {
            Ok(tok) => PageMode::Backward(tok),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_cursor", msg);
            }
        }
    } else if let Some(raw) = after_param {
        match CursorToken::decode_watermark(raw, scope, state_filter) {
            Ok(tok) => PageMode::Forward(tok),
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_cursor", msg);
            }
        }
    } else {
        PageMode::FirstBackward
    };

    let mut jobs = match state.backend.list_jobs() {
        Ok(j) => j,
        Err(err) => return backend_unavailable_response(&err, true),
    };
    if let AuthIdentity::Tenant(tid) = auth {
        jobs.retain(|j| j.tenant_id == tid);
    }

    let page = match paginate_jobs(jobs, scope, state_filter, mode, limit) {
        Ok(page) => page,
        Err(msg) => {
            return HttpResponse::error(
                true,
                503,
                "Service Unavailable",
                "cursor_unavailable",
                msg,
            );
        }
    };
    let items: Vec<JsonValue> = page.items.iter().map(frontend_sandbox_to_json).collect();

    let mut obj = JsonObject::new();
    obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
    obj.insert("sandboxes".into(), JsonValue::Array(items));
    obj.insert("limit".into(), JsonValue::from(page.limit as u64));
    match page.next_cursor {
        NextCursor::More(tok) => {
            obj.insert("next_cursor".into(), JsonValue::from(tok));
        }
        NextCursor::Done => {
            obj.insert("next_cursor".into(), JsonValue::Null);
        }
        NextCursor::Omitted => {}
    }
    obj.insert("watermark".into(), JsonValue::from(page.watermark));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn frontend_sandbox_to_json(job: &JobSummary) -> JsonValue {
    let mut val = job_summary_to_json(job);
    if let JsonValue::Object(ref mut map) = val {
        map.insert("tenant_id".into(), JsonValue::from(job.tenant_id));
    }
    val
}

fn handle_frontend_get_sandbox(id_str: &str, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_job_id", &msg);
        }
    };

    let status = match state.backend.query_job(job_id) {
        Ok(st) => st,
        Err(err) => return backend_unavailable_response(&err, true),
    };
    if !status.found {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }
    if let AuthIdentity::Tenant(tid) = auth
        && status.create_request.is_none_or(|r| r.tenant_id != tid)
    {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("sandbox {} not found", job_id),
        );
    }

    let view = SandboxView::from_query_status(&status);
    let mut val = view.to_json_value();
    if let JsonValue::Object(ref mut map) = val {
        map.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
        if let Some(cr) = status.create_request {
            map.insert("tenant_id".into(), JsonValue::from(cr.tenant_id));
            map.insert("cpu_millis".into(), JsonValue::from(cr.cpu_millis));
            map.insert("memory_mib".into(), JsonValue::from(cr.memory_mib));
        }
    }
    HttpResponse::json(200, "OK", &val)
}

fn handle_frontend_list_workers(state: &ApiState) -> HttpResponse {
    if let Some(ref membership) = state.membership {
        let workers = match membership.list_membership_workers() {
            Ok(w) => w,
            Err(err) => return membership_unavailable_response(&err, true),
        };
        let mut ready = 0u64;
        let mut draining = 0u64;
        let mut reclaimable = 0u64;
        for w in &workers {
            if w.draining {
                draining += 1;
            } else {
                ready += 1;
            }
            if w.reclaimable {
                reclaimable += 1;
            }
        }
        let mut summary = JsonObject::new();
        summary.insert("total".into(), JsonValue::from(workers.len() as u64));
        summary.insert("ready".into(), JsonValue::from(ready));
        summary.insert("draining".into(), JsonValue::from(draining));
        summary.insert("reclaimable".into(), JsonValue::from(reclaimable));

        let items: Vec<JsonValue> = workers.iter().map(membership_worker_to_json).collect();
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
        obj.insert("workers".into(), JsonValue::Array(items));
        obj.insert("summary".into(), JsonValue::Object(summary));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }

    let workers = match state.backend.list_workers() {
        Ok(w) => w,
        Err(err) => return backend_unavailable_response(&err, true),
    };

    let mut ready = 0u64;
    let mut draining = 0u64;
    let mut reclaimable = 0u64;
    for w in &workers {
        if w.draining {
            draining += 1;
        } else {
            ready += 1;
        }
        if w.reclaimable {
            reclaimable += 1;
        }
    }

    let mut summary = JsonObject::new();
    summary.insert("total".into(), JsonValue::from(workers.len() as u64));
    summary.insert("ready".into(), JsonValue::from(ready));
    summary.insert("draining".into(), JsonValue::from(draining));
    summary.insert("reclaimable".into(), JsonValue::from(reclaimable));

    let items: Vec<JsonValue> = workers.iter().map(worker_summary_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
    obj.insert("workers".into(), JsonValue::Array(items));
    obj.insert("summary".into(), JsonValue::Object(summary));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn handle_frontend_quotas(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let shard_ids = reconcile_all_shards(state);

    match auth {
        AuthIdentity::Tenant(tid) => {
            let Some(snap) = state.tenants.quota_snapshot(tid, &shard_ids) else {
                return HttpResponse::error(
                    true,
                    404,
                    "Not Found",
                    "not_found",
                    &format!("tenant {tid} not found"),
                );
            };
            let mut obj = JsonObject::new();
            obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
            obj.insert(
                "quotas".into(),
                JsonValue::Array(vec![quota_snapshot_to_json(&snap)]),
            );
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        AuthIdentity::Admin | AuthIdentity::Unauthenticated => {
            if let Some(raw_tid) = req.query_param("tenant_id") {
                let Ok(tid) = raw_tid.trim().parse::<u64>() else {
                    return HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "invalid tenant_id query parameter",
                    );
                };
                let Some(snap) = state.tenants.quota_snapshot(tid, &shard_ids) else {
                    return HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "not_found",
                        &format!("tenant {tid} not found"),
                    );
                };
                let mut obj = JsonObject::new();
                obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
                obj.insert(
                    "quotas".into(),
                    JsonValue::Array(vec![quota_snapshot_to_json(&snap)]),
                );
                return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
            }
            let tenants = state.tenants.list_tenants();
            let mut items = Vec::with_capacity(tenants.len());
            for t in tenants {
                if let Some(snap) = state.tenants.quota_snapshot(t.tenant_id, &shard_ids) {
                    items.push(quota_snapshot_to_json(&snap));
                }
            }
            let mut obj = JsonObject::new();
            obj.insert("surface".into(), JsonValue::from("frontend_readonly_v1"));
            obj.insert("quotas".into(), JsonValue::Array(items));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
    }
}

// ============================================================================
// 2. Tenancy Admin & Inspection (`/v1/tenants*`)
// ============================================================================
